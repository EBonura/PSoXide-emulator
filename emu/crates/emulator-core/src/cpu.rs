//! MIPS R3000A CPU.
//!
//! Instruction set coverage is checked opcode by opcode against the MIPS
//! architecture and the PSX-SPX CPU chapters. The decoder itself is
//! intentionally a flat match on the primary opcode field -- we'll refactor
//! to a jump table only if a profiler says to.
//!
//! ## Provenance
//!
//! The instruction semantics, load-delay and branch-delay rules, COP0
//! exception entry and the GTE interrupt interaction come from the MIPS
//! architecture and nocash PSX-SPX; instruction costs and load-shadow
//! behaviour are fitted to this project's console measurements (hardware
//! tests CPU timing records). Three behaviours are `gate-pinned`: the
//! interrupt line is sampled only at branch boundaries, CAUSE is rewritten
//! (not merged) at exception entry, and the cycle for an instruction is
//! charged before it executes. All three were first chosen to reproduce a
//! PCSX-Redux trace while the project still had a real-BIOS path and they
//! stay because the compat frame hashes depend on them; the console has not
//! been measured against them. This module has not been rewritten
//! clean-room as a whole. See `LICENSE` and `docs/PROVENANCE.md`.

use psx_hw::memory;
use psx_trace::InstructionRecord;
use thiserror::Error;

use crate::bus::{AccessWidth, Bus, CcDmaEvent};
use crate::freelook::{self, FreelookState};
use psx_gte_core::Gte;

pub mod block;
mod branch;
mod icache;
mod idle;
pub mod jit_abi;
mod timing;

use block::{BlockCache, Cursor, DecodedOp, OpClass};
use branch::branch_target;
use icache::InstructionCache;
use timing::cycle_cost;

const CACHE_CONTROL_TAG: u32 = 1 << 2;
const CACHE_CONTROL_IBLKSZ_SHIFT: u32 = 8;
const CACHE_CONTROL_IBLKSZ_MASK: u32 = 3 << CACHE_CONTROL_IBLKSZ_SHIFT;
const CACHE_CONTROL_IS1: u32 = 1 << 11;
/// "No streaming": the core waits for a whole line fill before executing any
/// of it. Clear in the BIOS value. hwtest v1.22 record `0xE9` sets it and a
/// cold sweep goes from 9 clocks a line to 13.
const CACHE_CONTROL_NOSTR: u32 = 1 << 17;
/// COP0 Status.CU2: permit GTE register transfers and commands.
const COP0_STATUS_CU2: u32 = 1 << 30;
/// Retail BIOS state after `FlushCache` returns: scratchpad and I-cache
/// enabled, four-word I-cache refills, and the normal bus-control bits.
const CACHE_CONTROL_BIOS_NORMAL: u32 = 0x0001_e988;

/// Cycles after `MTC2` to LZCS (data reg 30) before the recomputed LZCR
/// (data reg 31) is readable. A read inside this window returns the prior
/// count -- the off-by-one observed on real hardware for a back-to-back
/// `mtc2 lzcs; mfc2 lzcr`.
/// Superseded measurement: a 2026-07-15 SCPH-9902 capture read this as one
/// intervening instruction being sufficient. The 2026-08-07 v1.17 capture on
/// the suite's reference console measures the window one instruction wider:
/// conformance 0x79 (one nop between the write and the read) returns the
/// PRIOR count 8, while 0x7A-0x7D (two or more nops) return the fresh 31.
const LZCR_RESULT_LATENCY: u64 = 3;
/// Short result window for commands that write MAC0.
const MAC0_RESULT_LATENCY: u64 = 2;

/// Errors raised during instruction execution.
#[derive(Error, Debug, PartialEq, Eq)]
pub enum ExecutionError {
    /// Decoder encountered a primary opcode we haven't implemented yet.
    #[error("unimplemented primary opcode {opcode:#04x} at pc={pc:#010x} (instr={instr:#010x})")]
    Unimplemented {
        /// Primary opcode field (bits 31..=26).
        opcode: u8,
        /// PC at which the offending instruction was fetched.
        pc: u32,
        /// Raw 32-bit instruction word.
        instr: u32,
    },

    /// Decoder encountered a SPECIAL funct value we haven't implemented yet.
    #[error("unimplemented SPECIAL funct {funct:#04x} at pc={pc:#010x} (instr={instr:#010x})")]
    UnimplementedSpecial {
        /// Function field (bits 5..=0) for primary opcode 0.
        funct: u8,
        /// PC at which the offending instruction was fetched.
        pc: u32,
        /// Raw 32-bit instruction word.
        instr: u32,
    },

    /// Strict HLE mode (see [`Bus::set_hle_strict`]) reached a BIOS
    /// function the HLE does not implement. The CPU stops at the dispatch
    /// vector before the call has any effect.
    #[error("unimplemented HLE BIOS call {table}({func:02X}h) {name} (ra={ra:#010x})")]
    HleUnimplemented {
        /// Dispatch table letter, `A`, `B` or `C`.
        table: char,
        /// Function number from `$t1`.
        func: u8,
        /// Conventional function name, or `"?"`.
        name: &'static str,
        /// Caller's return address.
        ra: u32,
    },
}

/// Lightweight return value of `Cpu::execute_one`. Carries just
/// the per-instruction trace payload that differs between the
/// HLE-BIOS shortcut path (`pc` is the BIOS-call entry, `instr` is 0)
/// and the normal interpreter path (`pc` is the pre-execution PC,
/// `instr` is the fetched word). Lets `step_traced` build a full
/// `InstructionRecord` without `step` paying for the 256-byte COP2
/// snapshot or the 128-byte GPRs copy.
struct ExecutedInstruction {
    record_pc: u32,
    record_instr: u32,
}

/// Emulator-owned instruction-cache counters.
///
/// These counters observe timing already charged to the emulated CPU. They do
/// not participate in guest state and are reset when a save state is loaded.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InstructionCacheProfileSnapshot {
    /// Instruction fetches that filled one or more cache words.
    pub refill_events: u64,
    /// Cache words fetched across all refill events.
    pub refill_words: u64,
    /// CPU stall cycles already charged for those refills.
    pub refill_stall_cycles: u64,
}

/// Why an instruction-cache fetch had to refill.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstructionCacheMissKind {
    /// The selected direct-mapped set contained a different physical tag.
    Tag,
    /// The tag matched, but the requested word's valid bit was clear.
    InvalidWord,
}

/// One exact instruction-cache refill observed by the emulator.
///
/// This is diagnostic metadata only. It is excluded from save states and does
/// not affect guest-visible state or timing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InstructionCacheRefillEvent {
    /// Virtual PC whose fetch triggered the refill.
    pub fetch_pc: u32,
    /// Direct-mapped cache set, in the range 0..=255.
    pub cache_set: u8,
    /// Incoming physical 16-byte cache-line address.
    pub incoming_line: u32,
    /// Incoming physical tag bits.
    pub incoming_tag: u32,
    /// Previous physical line reconstructed from the victim tag and set.
    pub victim_line: u32,
    /// Previous physical tag bits.
    pub victim_tag: u32,
    /// Victim per-word valid mask before replacement/refill.
    pub victim_valid_mask: u8,
    /// Whether this was a tag replacement or an invalid-word refill.
    pub miss_kind: InstructionCacheMissKind,
    /// Number of words fetched from the instruction bus.
    pub fill_words: u8,
    /// CPU stall cycles already charged for the refill.
    pub stall_cycles: u32,
}

/// Emulator-owned breakdown of CPU cycles charged while retiring guest code.
///
/// The buckets are observational only: enabling them does not alter guest
/// state or the emulated cycle counter. `stack_ram_load_stall_cycles` is a
/// subset of `ram_load_stall_cycles`, so callers must not add it to
/// [`Self::total_profiled_cycles`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CpuCycleProfileSnapshot {
    /// One-cycle issue cost charged for ordinary retired instructions.
    pub issue_cycles: u64,
    /// Main-RAM load stalls, including refresh waits and unaligned merge work.
    pub ram_load_stall_cycles: u64,
    /// Main-RAM load stalls whose addressing base register was `$sp`.
    pub stack_ram_load_stall_cycles: u64,
    /// Main-RAM store stalls, including read/modify/write store forms.
    pub ram_store_stall_cycles: u64,
    /// Stalls charged by MMIO or expansion-bus data accesses.
    pub mmio_stall_cycles: u64,
    /// I-cache refill stalls already charged by the instruction fetch path.
    pub icache_refill_stall_cycles: u64,
    /// Stalls from uncached instruction fetches.
    pub uncached_fetch_stall_cycles: u64,
    /// Interlock stalls before issuing a GTE command while the GTE is busy.
    pub gte_busy_stall_cycles: u64,
    /// Interlock stalls on `MFHI`/`MFLO` while multiply/divide is busy.
    pub muldiv_interlock_stall_cycles: u64,
    /// CPU-charged cycles not covered by the named buckets above.
    pub other_stall_cycles: u64,
}

impl CpuCycleProfileSnapshot {
    /// Sum of the disjoint cycle buckets in this snapshot.
    pub fn total_profiled_cycles(self) -> u64 {
        self.issue_cycles
            .saturating_add(self.ram_load_stall_cycles)
            .saturating_add(self.ram_store_stall_cycles)
            .saturating_add(self.mmio_stall_cycles)
            .saturating_add(self.icache_refill_stall_cycles)
            .saturating_add(self.uncached_fetch_stall_cycles)
            .saturating_add(self.gte_busy_stall_cycles)
            .saturating_add(self.muldiv_interlock_stall_cycles)
            .saturating_add(self.other_stall_cycles)
    }

    /// Saturating per-field difference from an earlier snapshot.
    pub fn delta_since(self, earlier: Self) -> Self {
        Self {
            issue_cycles: self.issue_cycles.saturating_sub(earlier.issue_cycles),
            ram_load_stall_cycles: self
                .ram_load_stall_cycles
                .saturating_sub(earlier.ram_load_stall_cycles),
            stack_ram_load_stall_cycles: self
                .stack_ram_load_stall_cycles
                .saturating_sub(earlier.stack_ram_load_stall_cycles),
            ram_store_stall_cycles: self
                .ram_store_stall_cycles
                .saturating_sub(earlier.ram_store_stall_cycles),
            mmio_stall_cycles: self
                .mmio_stall_cycles
                .saturating_sub(earlier.mmio_stall_cycles),
            icache_refill_stall_cycles: self
                .icache_refill_stall_cycles
                .saturating_sub(earlier.icache_refill_stall_cycles),
            uncached_fetch_stall_cycles: self
                .uncached_fetch_stall_cycles
                .saturating_sub(earlier.uncached_fetch_stall_cycles),
            gte_busy_stall_cycles: self
                .gte_busy_stall_cycles
                .saturating_sub(earlier.gte_busy_stall_cycles),
            muldiv_interlock_stall_cycles: self
                .muldiv_interlock_stall_cycles
                .saturating_sub(earlier.muldiv_interlock_stall_cycles),
            other_stall_cycles: self
                .other_stall_cycles
                .saturating_sub(earlier.other_stall_cycles),
        }
    }

    /// Saturating per-field sum with another snapshot.
    pub fn saturating_add(self, other: Self) -> Self {
        Self {
            issue_cycles: self.issue_cycles.saturating_add(other.issue_cycles),
            ram_load_stall_cycles: self
                .ram_load_stall_cycles
                .saturating_add(other.ram_load_stall_cycles),
            stack_ram_load_stall_cycles: self
                .stack_ram_load_stall_cycles
                .saturating_add(other.stack_ram_load_stall_cycles),
            ram_store_stall_cycles: self
                .ram_store_stall_cycles
                .saturating_add(other.ram_store_stall_cycles),
            mmio_stall_cycles: self
                .mmio_stall_cycles
                .saturating_add(other.mmio_stall_cycles),
            icache_refill_stall_cycles: self
                .icache_refill_stall_cycles
                .saturating_add(other.icache_refill_stall_cycles),
            uncached_fetch_stall_cycles: self
                .uncached_fetch_stall_cycles
                .saturating_add(other.uncached_fetch_stall_cycles),
            gte_busy_stall_cycles: self
                .gte_busy_stall_cycles
                .saturating_add(other.gte_busy_stall_cycles),
            muldiv_interlock_stall_cycles: self
                .muldiv_interlock_stall_cycles
                .saturating_add(other.muldiv_interlock_stall_cycles),
            other_stall_cycles: self
                .other_stall_cycles
                .saturating_add(other.other_stall_cycles),
        }
    }
}

/// Where the CPU waited rather than worked, plus its main-RAM data traffic.
///
/// Collected alongside [`CpuCycleProfileSnapshot`] (same enable flag) and
/// just as observational: it never changes guest state or timing.
///
/// A wait loop is a short backward branch (at most
/// [`WAIT_LOOP_MAX_SPAN`] bytes) taken again to the same target without any
/// store in between, other than stores through `$sp`: the shape of
/// `while (!flag) {}` polling, including Sony's libetc `VSync`, which counts
/// a volatile timeout local down on the stack every iteration. The first
/// iteration arms the detector, every later one is charged here, split by
/// what the loop reads. It is a heuristic: a loop that does real work
/// without storing outside its stack frame (a checksum over memory, say) is
/// counted as waiting too.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CpuWaitProfileSnapshot {
    /// Wait loops that read an I/O register (GPUSTAT, DMA, CD, timers, IRQ).
    pub hardware_poll: CpuCycleProfileSnapshot,
    /// Wait loops that only read memory (vblank counters, event flags).
    pub memory_poll: CpuCycleProfileSnapshot,
    /// Cycles an HLE kernel call spent retrying a wait (WaitEvent, DrawSync).
    pub hle_wait_cycles: u64,
    /// Main-RAM data loads retired while profiling.
    pub ram_loads: u64,
    /// Main-RAM data stores retired while profiling.
    pub ram_stores: u64,
}

impl CpuWaitProfileSnapshot {
    /// Every cycle charged to waiting: both poll kinds plus HLE waits.
    pub fn total_wait_cycles(self) -> u64 {
        self.hardware_poll
            .total_profiled_cycles()
            .saturating_add(self.memory_poll.total_profiled_cycles())
            .saturating_add(self.hle_wait_cycles)
    }
}

/// Longest loop body, in bytes from the branch target to the delay slot,
/// the wait-loop detector treats as polling.
pub const WAIT_LOOP_MAX_SPAN: u32 = 128;

/// Per-iteration state of the wait-loop detector.
#[derive(Clone, Copy, Debug, Default)]
struct WaitLoopTracker {
    armed: bool,
    target: u32,
    stored: bool,
    polled_io: bool,
    start: CpuCycleProfileSnapshot,
}

/// Emulator-owned exact dynamic instruction-class counts.
///
/// All fields are observational and excluded from save states. Memory access
/// widths and regions are classified from the pre-execution register state,
/// matching the effective address used by the instruction itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InstructionClassProfileSnapshot {
    /// Retired instructions observed while profiling was enabled.
    pub instructions: u64,
    /// Zero-word NOP instructions.
    pub nops: u64,
    /// Instructions executed in a branch or jump delay slot.
    pub delay_slot_instructions: u64,
    /// Zero-word NOPs executed in a delay slot.
    pub delay_slot_nops: u64,
    /// Loads executed in a delay slot.
    pub delay_slot_loads: u64,
    /// Stores executed in a delay slot.
    pub delay_slot_stores: u64,
    /// Control-flow instructions executed in a delay slot.
    pub delay_slot_control_flow: u64,
    /// Byte-width loads (`LB`/`LBU`).
    pub byte_loads: u64,
    /// Halfword-width loads (`LH`/`LHU`).
    pub halfword_loads: u64,
    /// Aligned word loads, including `LWC2`.
    pub word_loads: u64,
    /// Unaligned merge loads (`LWL`/`LWR`).
    pub unaligned_loads: u64,
    /// Byte-width stores (`SB`).
    pub byte_stores: u64,
    /// Halfword-width stores (`SH`).
    pub halfword_stores: u64,
    /// Aligned word stores, including `SWC2`.
    pub word_stores: u64,
    /// Unaligned merge stores (`SWL`/`SWR`).
    pub unaligned_stores: u64,
    /// Data accesses targeting mirrored main RAM.
    pub ram_accesses: u64,
    /// Data accesses targeting the mapped scratchpad alias.
    pub scratchpad_accesses: u64,
    /// Data accesses targeting peripheral/expansion MMIO.
    pub mmio_accesses: u64,
    /// Data accesses outside the preceding regions.
    pub other_accesses: u64,
    /// Loads whose effective-address base register is `$sp`.
    pub sp_relative_loads: u64,
    /// Stores whose effective-address base register is `$sp`.
    pub sp_relative_stores: u64,
    /// `LUI` instructions.
    pub lui: u64,
    /// Non-linking direct `J` instructions.
    pub direct_jumps: u64,
    /// Direct linking `JAL` instructions.
    pub jal: u64,
    /// Register-indirect linking `JALR` instructions.
    pub jalr: u64,
    /// Conditional branch instructions, including REGIMM forms.
    pub conditional_branches: u64,
    /// Signed and unsigned multiply instructions.
    pub multiply: u64,
    /// Signed and unsigned divide instructions.
    pub divide: u64,
    /// COP2 register transfer instructions.
    pub gte_register_transfers: u64,
    /// COP2 GTE command instructions.
    pub gte_commands: u64,
}

impl InstructionClassProfileSnapshot {
    /// Saturating per-field difference from an earlier snapshot.
    pub fn delta_since(self, earlier: Self) -> Self {
        macro_rules! delta {
            ($field:ident) => {
                self.$field.saturating_sub(earlier.$field)
            };
        }
        Self {
            instructions: delta!(instructions),
            nops: delta!(nops),
            delay_slot_instructions: delta!(delay_slot_instructions),
            delay_slot_nops: delta!(delay_slot_nops),
            delay_slot_loads: delta!(delay_slot_loads),
            delay_slot_stores: delta!(delay_slot_stores),
            delay_slot_control_flow: delta!(delay_slot_control_flow),
            byte_loads: delta!(byte_loads),
            halfword_loads: delta!(halfword_loads),
            word_loads: delta!(word_loads),
            unaligned_loads: delta!(unaligned_loads),
            byte_stores: delta!(byte_stores),
            halfword_stores: delta!(halfword_stores),
            word_stores: delta!(word_stores),
            unaligned_stores: delta!(unaligned_stores),
            ram_accesses: delta!(ram_accesses),
            scratchpad_accesses: delta!(scratchpad_accesses),
            mmio_accesses: delta!(mmio_accesses),
            other_accesses: delta!(other_accesses),
            sp_relative_loads: delta!(sp_relative_loads),
            sp_relative_stores: delta!(sp_relative_stores),
            lui: delta!(lui),
            direct_jumps: delta!(direct_jumps),
            jal: delta!(jal),
            jalr: delta!(jalr),
            conditional_branches: delta!(conditional_branches),
            multiply: delta!(multiply),
            divide: delta!(divide),
            gte_register_transfers: delta!(gte_register_transfers),
            gte_commands: delta!(gte_commands),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProfiledDataAccess {
    RamLoad { stack_relative: bool },
    RamStore,
    Mmio,
    Other,
}

/// How far behind a RAM load the core is, and which register it fills.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
struct LoadShadow {
    position: u8,
    register: u8,
}

/// MIPS R3000A CPU state.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Cpu {
    pc: u32,
    gprs: [u32; 32],
    /// COP0 (System Control) registers: SR, Cause, EPC, BadVaddr, etc.
    /// Most of these are untouched by early BIOS init; the important
    /// one early on is `SR` (index 12) which gates interrupts and
    /// cache isolation.
    cop0: [u32; 32],
    /// CPU-internal cache-control register at `0xFFFE_0130` (BCC).
    /// It lives here rather than on [`Bus`] because isolated cache
    /// operations and instruction fetch both terminate inside the CPU.
    cache_control: u32,
    /// 4 KiB direct-mapped instruction cache, including tag RAM,
    /// per-word valid bits, and code RAM. This is architectural state:
    /// stale cached code must survive save/load just as it does execution.
    instruction_cache: InstructionCache,
    /// Monotonically increasing step counter. We use "instructions
    /// retired" as our tick metric; cycle-accurate timing lands when
    /// the scheduler does.
    tick: u64,
    /// Branch-delay slot machinery. A branch instruction sets this to
    /// `Some(target)`; the *next* instruction executes as the delay
    /// slot, and *after* it retires PC jumps to `target` instead of
    /// the usual `pc + 4`.
    pending_pc: Option<u32>,
    /// One-slot load-delay machinery. `LW` (and friends) stage their
    /// result here instead of committing immediately; the commit
    /// happens at the end of the *next* instruction's `step`, so the
    /// delay-slot instruction observes the old register value -- which
    /// is what the R3000A hardware does.
    pending_load: Option<(u8, u32)>,
    /// Load staged at the start of `step` and held during `execute`.
    /// Separate from `pending_load` so `set_gpr` can look at it and
    /// squash a same-register writeback when a non-load in the delay
    /// slot writes the same target -- R3000 load-delay semantics.
    committing_load: Option<(u8, u32)>,
    /// Bus cycle at which the in-flight GTE command's result becomes
    /// available. Reading a GTE result register (MFC2/CFC2/SWC2) or issuing
    /// another GTE command before this point stalls the CPU, matching the
    /// hardware load-on-result behaviour; interleaving independent work
    /// between an op and its result read hides the latency. The emulator
    /// computes GTE results eagerly, so this models timing only.
    gte_busy_until: u64,
    /// A RAM load is still on the bus and the instructions behind it may be
    /// running under it. See [`Cpu::hides_in_load_shadow`].
    #[serde(default)]
    load_shadow: Option<LoadShadow>,
    /// Hardware GTE result-read latency. Unlike MAC1-3/SXY/SZ, MAC0 (data
    /// reg 24) and LZCR (data reg 31) are not always readable the instant
    /// their producing operation issues. The eager GTE core computes the
    /// result immediately, so these fields preserve what silicon exposes
    /// during the short settling window.
    gte_mac0_ready_at: u64,
    gte_mac0_stale: u32,
    gte_lzcr_ready_at: u64,
    gte_lzcr_stale: u32,
    /// Tick of the most recent MTC2/CTC2.
    gte_last_write_tick: u64,
    /// NCLIP samples SXY2 in two different pipeline phases. When MTC2 SXY2
    /// immediately precedes NCLIP, the early `+SX1*SY2 + SX2*SY0` products
    /// can see the previous SXY2 while the later negative products see the
    /// current register. An active RTPT result pipeline lets packed SXY writes
    /// forward the new Y into that early phase; without it (or with spaced
    /// writes), the previous Y remains visible. This history/cadence rule
    /// reproduces the burned-EXE instruction shapes measured on SCPH-9902.
    gte_sxy2_write_tick: u64,
    gte_prev_sxy2_x: i16,
    gte_prev_sxy2_y: i16,
    /// Provenance of the live and just-overwritten SXY2 latches. RTPS/RTPT
    /// output can forward through an immediate CPU SXY2 overwrite into
    /// NCLIP's early product; a prior CPU-written SXY2 cannot.
    #[serde(default)]
    gte_sxy2_from_transform: bool,
    #[serde(default)]
    gte_prev_sxy2_from_transform: bool,
    gte_sxy_write_tick: [u64; 3],
    /// RTPT leaves the SXY result pipeline active across following NCLIPs.
    /// In that state, a non-packed full SXY rewrite cannot forward SXY2.y to
    /// NCLIP's first product. Consecutive NCLIPs retain the state; any other
    /// GTE command drains/replaces it.
    gte_nclip_rtpt_history: bool,
    /// CPU tick of the NCLIP/RTPT operation that most recently fed that
    /// result pipeline. The latch survives tight command sequences but not
    /// unrelated game/test work thousands of instructions later.
    gte_nclip_history_tick: u64,
    /// OP's first MAC row can consume the previous IR3 when the command
    /// immediately follows MTC2 IR3. The burned test's predecessor left
    /// IR3=0x0567, producing MAC1=-1074 exactly; the later rows see the new
    /// IR3=0x0600.
    gte_ir3_write_tick: u64,
    gte_prev_ir3: u32,
    gte_last_mtc2_ir3: u32,
    /// Most recent CPU write to MAC0..MAC3. An immediately following GTE
    /// command can reach the same result write port while MTC2 still owns it;
    /// the CPU write wins that one component (observed as OP MAC3 remaining
    /// zero while MAC1/MAC2 complete normally).
    gte_mac_write_tick: u64,
    gte_mac_write_reg: u8,
    gte_mac_write_value: u32,
    /// Diagnostic: bypass the MAC0/LZCR stale-read model entirely.
    /// Seeded from an env var at [`Cpu::new`] -- excluded from save
    /// states (loading doesn't re-run `Cpu::new`, so this and its two
    /// siblings below always come back to their type default, i.e.
    /// hazard modelling off, regardless of the process's env at save
    /// time; re-set the env var and start a fresh emulator instance
    /// to resume a hazard-repro session).
    #[serde(skip)]
    gte_read_latency_bypass: bool,
    /// HWB-010 hazard model: a V0 MVMVA or RTPS issued within
    /// `gte_v0x_window` ticks of an MTC2 VXY0 write computes its first
    /// transform row with the PREVIOUS V0.x (the GTE's sequential row
    /// pipeline runs MAC1 first;
    /// the write commits between the MAC1 and MAC2 windows). Measured on
    /// silicon with six exact arithmetic confirmations across two live
    /// hardware captures, HWB-009 and HWB-010. On hardware
    /// the slip is INTERMITTENT (gated by external bus traffic the
    /// emulator does not model), so a deterministic always-fire is
    /// strictly worse than silicon for well-spaced code: env-gated OFF
    /// by default. `PSOXIDE_GTE_V0X_STALE=1` enables (deterministic
    /// fire inside the window -- the reproduction mode);
    /// `PSOXIDE_GTE_V0X_WINDOW=N` tunes the window (default 2 = the
    /// engine's mtc2-xy; mtc2-z; cop2 hot-path spacing).
    #[serde(skip)]
    gte_v0x_hazard: bool,
    #[serde(skip)]
    gte_v0x_window: u64,
    /// Tick of the most recent MTC2 to VXY0 (data reg 0) and the V0.x
    /// value it overwrote (what a hazarded MAC1 phase reads).
    gte_v0xy_write_tick: u64,
    gte_prev_v0x: i16,
    /// Bus cycle at which the multiply/divide unit's HI/LO result becomes
    /// available. MFHI/MFLO stall to this point (the R3000A HI/LO interlock),
    /// and interleaving work between a MULT/DIV and its result read hides the
    /// latency. Results are computed eagerly, so this models timing only.
    hilo_busy_until: u64,
    hi: u32,
    lo: u32,
    /// When a SYSCALL/BREAK/exception fires, the post-retire PC goes
    /// here instead of `pc + 4` or a pending branch target. The value
    /// is the exception vector (0x8000_0080 or 0xBFC0_0180 depending on
    /// the BEV bit in SR).
    pending_exception_pc: Option<u32>,
    /// A side-loaded EXE entered its guest-installed unresolved-exception
    /// callback through the synthetic HLE kernel frame.
    hle_exception_active: bool,
    /// Per-ExcCode (0..=31) count of exception entries. Diagnostic only.
    /// Excluded from save states.
    #[serde(skip)]
    exception_counts: [u64; 32],
    /// Count of `step()` calls where `bus.external_interrupt_pending()`
    /// was true -- answers "did the IRQ line ever go high from the
    /// CPU's point of view?". Diagnostic. Excluded from save states.
    #[serde(skip)]
    irq_line_high_steps: u64,
    /// Count of `step()` calls where `should_take_interrupt()` was
    /// true -- answers "did we reach the threshold that enters an IRQ
    /// exception?". Excluded from save states.
    #[serde(skip)]
    should_take_interrupt_steps: u64,
    /// Address of a GTE command about to execute, recorded at the start of
    /// the instruction before it when no interrupt was pending then. An
    /// interrupt found pending when that command starts was raised during
    /// the instruction before it, the case where silicon runs the command
    /// and takes the interrupt with EPC still on it. Saved: a state taken right
    /// after the instruction before the command (where it was armed) must still
    /// have it when the command runs.
    gte_irq_watch: Option<u32>,
    /// The last instruction was a branch or jump, taken or not, so the next
    /// one sits in its delay slot. `pending_pc` only records a taken
    /// branch's target; a fault in the delay slot of a branch that was not
    /// taken still reports Cause.BD and EPC on the branch.
    branch_delay_next: bool,
    /// The instruction now executing sits in a branch delay slot. Read by
    /// the fault paths that are not handed `in_delay_slot`. Only meaningful
    /// inside `step`, so never saved.
    #[serde(skip)]
    executing_in_branch_delay: bool,
    /// Emulator-owned instruction-cache refill profile. Excluded from save
    /// states because it is diagnostic history, not emulated hardware state.
    #[serde(skip)]
    instruction_cache_profile: InstructionCacheProfileSnapshot,
    /// Opt-in exact refill-event capture. Disabled during ordinary play.
    #[serde(skip)]
    instruction_cache_event_profile_enabled: bool,
    /// Most recent refill, drained by an emulator-owned profiler after each
    /// step. At most one instruction fetch occurs per interpreter step.
    #[serde(skip)]
    last_instruction_cache_refill: Option<InstructionCacheRefillEvent>,
    /// Opt-in CPU cycle attribution. Kept off on the normal interpreter path
    /// so profiling cannot become a host-performance tax for regular play.
    #[serde(skip)]
    cpu_cycle_profile_enabled: bool,
    /// Emulator-owned CPU cycle attribution history. Diagnostic only.
    #[serde(skip)]
    cpu_cycle_profile: CpuCycleProfileSnapshot,
    /// Wait-loop and RAM-traffic attribution, enabled with the cycle profile.
    #[serde(skip)]
    cpu_wait_profile: CpuWaitProfileSnapshot,
    #[serde(skip)]
    wait_loop: WaitLoopTracker,
    /// Opt-in exact instruction-class profiler.
    #[serde(skip)]
    instruction_class_profile_enabled: bool,
    /// Scratchpad accesses by `(pc, 32-byte line)`, recorded while the instruction-class profile runs.
    #[serde(skip)]
    scratchpad_log: Option<std::collections::HashMap<(u32, u16), u64>>,
    /// Dynamic instruction-class totals. Diagnostic only.
    #[serde(skip)]
    instruction_class_profile: InstructionClassProfileSnapshot,
    /// COP2 -- Geometry Transformation Engine. Holds 32 data + 32
    /// control registers and dispatches the GTE function set.
    cop2: Gte,
    /// Optional debug freelook camera delta injected into the GTE view
    /// transform for RTPS/RTPT. Off by default; set by the frontend.
    /// Host-side debug camera hack, not emulated game state -- excluded
    /// from save states, always comes back disabled on load (the
    /// frontend re-applies it every frame from its own UI state anyway).
    #[serde(skip)]
    freelook: FreelookState,
    /// Depth of nested exception handlers. Incremented on every
    /// exception entry (IRQ, syscall, break) and decremented on
    /// every `RFE`. `in_isr()` returns `true` iff this is > 0.
    /// Counted as depth (not boolean) so that nested RFEs don't
    /// spuriously clear the flag while we're still inside the
    /// outer handler -- critical for the parity harness's
    /// aggregation of clean IRQ entries, which must continue
    /// across nested syscalls/IRQs inside the handler body.
    isr_depth: u32,
    /// Latched on the *clean* (depth 0 → 1) entry: `true` iff the
    /// outermost exception was an `Interrupt` (cause=0). Stays set
    /// until `isr_depth` returns to 0 via the final RFE. Mirrors
    /// the condition the trace recorder uses to hide an IRQ-handler body
    /// from the recorded trace. Syscall-entered spans clear this to
    /// false and stay that way until the outermost RFE.
    clean_irq_entry: bool,
    /// Decoded-block cache (`cpu/block.rs`). Host-side: a restored CPU
    /// starts empty and rebuilds from its I-cache.
    #[serde(skip)]
    blocks: BlockCache,
    /// Position inside the block being run, if any.
    #[serde(skip)]
    cursor: Cursor,
    /// Run from decoded blocks where they apply. On by default;
    /// `PSOXIDE_NO_BLOCK_CACHE=1` or [`Cpu::set_block_cache_enabled`]
    /// turns it off, leaving the plain per-instruction interpreter, which
    /// produces the same results.
    #[serde(skip, default = "block_cache_default")]
    block_cache_enabled: bool,
    /// `PSOXIDE_CHECK_CC_DMA=inject`: the word the next instruction fetch
    /// that reaches the bus returns instead of the real one (the silicon
    /// fault after a cache-control change under a busy DMA channel).
    #[serde(skip)]
    fetch_glitch: Option<u32>,
}

fn block_cache_default() -> bool {
    std::env::var_os("PSOXIDE_NO_BLOCK_CACHE").is_none()
}

/// Every MIPS I branch and jump: REGIMM, J, JAL, BEQ, BNE, BLEZ, BGTZ, and
/// SPECIAL JR/JALR. The instruction after any of them is a delay slot.
fn is_branch_or_jump(instr: u32) -> bool {
    match instr >> 26 {
        0x01..=0x07 => true,
        0x00 => matches!(instr & 0x3f, 0x08 | 0x09),
        _ => false,
    }
}

impl Cpu {
    /// Construct a CPU in its reset state.
    ///
    /// PC is seated at the KSEG1 BIOS reset vector (`0xBFC0_0000`) so
    /// the first fetch goes through the uncached path, matching
    /// hardware behaviour at power-on.
    pub fn new() -> Self {
        Self {
            pc: memory::bios::RESET_VECTOR,
            gprs: [0; 32],
            cop0: [0; 32],
            cache_control: 0,
            instruction_cache: InstructionCache::default(),
            tick: 0,
            pending_pc: None,
            pending_load: None,
            committing_load: None,
            gte_busy_until: 0,
            load_shadow: None,
            gte_mac0_ready_at: 0,
            gte_mac0_stale: 0,
            gte_lzcr_ready_at: 0,
            gte_lzcr_stale: 0,
            gte_last_write_tick: 0,
            gte_sxy2_write_tick: 0,
            gte_prev_sxy2_x: 0,
            gte_prev_sxy2_y: 0,
            gte_sxy2_from_transform: false,
            gte_prev_sxy2_from_transform: false,
            gte_sxy_write_tick: [0; 3],
            gte_nclip_rtpt_history: false,
            gte_nclip_history_tick: 0,
            gte_ir3_write_tick: 0,
            gte_prev_ir3: 0,
            gte_last_mtc2_ir3: 0,
            gte_mac_write_tick: 0,
            gte_mac_write_reg: u8::MAX,
            gte_mac_write_value: 0,
            // Default ON with the SILICON-MEASURED window (settle sweeps,
            // 2026-06-10): MAC0/LZCR are stale only for the immediately-next
            // instruction; one intervening instruction settles them. The
            // earlier guessed windows broke commercial culling; the measured
            // tick-1 window leaves libgte reads (>= +2 instructions) live.
            // PSOXIDE_GTE_READ_LATENCY=0 disables for A/B experiments.
            gte_read_latency_bypass: std::env::var("PSOXIDE_GTE_READ_LATENCY")
                .map(|v| v == "0")
                .unwrap_or(false),
            gte_v0x_hazard: std::env::var("PSOXIDE_GTE_V0X_STALE")
                .map(|v| v == "1")
                .unwrap_or(false),
            gte_v0x_window: std::env::var("PSOXIDE_GTE_V0X_WINDOW")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(2),
            gte_v0xy_write_tick: u64::MAX / 2,
            gte_prev_v0x: 0,
            hilo_busy_until: 0,
            hi: 0,
            lo: 0,
            pending_exception_pc: None,
            hle_exception_active: false,
            exception_counts: [0; 32],
            irq_line_high_steps: 0,
            should_take_interrupt_steps: 0,
            gte_irq_watch: None,
            branch_delay_next: false,
            executing_in_branch_delay: false,
            instruction_cache_profile: InstructionCacheProfileSnapshot::default(),
            instruction_cache_event_profile_enabled: false,
            last_instruction_cache_refill: None,
            cpu_cycle_profile_enabled: false,
            cpu_cycle_profile: CpuCycleProfileSnapshot::default(),
            cpu_wait_profile: CpuWaitProfileSnapshot::default(),
            wait_loop: WaitLoopTracker::default(),
            instruction_class_profile_enabled: false,
            scratchpad_log: None,
            instruction_class_profile: InstructionClassProfileSnapshot::default(),
            cop2: Gte::new(),
            freelook: FreelookState::default(),
            isr_depth: 0,
            clean_irq_entry: false,
            blocks: BlockCache::default(),
            cursor: Cursor::default(),
            block_cache_enabled: block_cache_default(),
            fetch_glitch: None,
        }
    }

    /// Run from decoded blocks (the default) or strictly one fetched
    /// instruction at a time. Both give identical results; the switch
    /// exists for lockstep checks.
    pub fn set_block_cache_enabled(&mut self, enabled: bool) {
        self.block_cache_enabled = enabled;
        self.cursor = Cursor::default();
    }

    /// Blocks decoded so far (built or rebuilt). Diagnostic.
    pub fn blocks_built(&self) -> u64 {
        self.blocks.built
    }

    /// Set the debug freelook camera delta (see [`FreelookState`]). The
    /// frontend calls this once per frame; `FreelookState::default()`
    /// (disabled) turns it off.
    pub fn set_freelook(&mut self, freelook: FreelookState) {
        self.freelook = freelook;
    }

    /// `true` while the CPU is inside any exception handler (at any
    /// nesting depth). Diagnostic.
    #[inline]
    pub fn in_isr(&self) -> bool {
        self.isr_depth > 0
    }

    /// `true` iff we're still inside the span of a *clean* IRQ
    /// entry -- i.e. the outermost handler on the exception stack
    /// was entered via `Interrupt` (cause=0) from user mode. Stays
    /// set across nested exceptions until the outermost RFE. Trace
    /// tooling uses this to decide whether to aggregate handler-body
    /// steps into the pre-IRQ record.
    #[inline]
    pub fn in_irq_handler(&self) -> bool {
        self.clean_irq_entry
    }

    /// COP2 (GTE) state. Diagnostics / UI surfaces only -- opcode
    /// dispatch goes through the inherent methods directly.
    #[inline]
    pub fn cop2(&self) -> &Gte {
        &self.cop2
    }

    /// Cumulative exception counts, keyed by CAUSE.ExcCode. Diagnostic.
    #[inline]
    pub fn exception_counts(&self) -> &[u64; 32] {
        &self.exception_counts
    }

    /// How many `step()` calls observed the IRQ line high.
    #[inline]
    pub fn irq_line_high_steps(&self) -> u64 {
        self.irq_line_high_steps
    }

    /// How many `step()` calls would have entered an IRQ exception.
    #[inline]
    pub fn should_take_interrupt_steps(&self) -> u64 {
        self.should_take_interrupt_steps
    }

    /// Seed CPU state from a PSX-EXE header so the next `step()`
    /// enters the homebrew at its entry point. Used for
    /// `PSOXIDE_EXE` side-loading that bypasses the BIOS.
    ///
    /// The corresponding payload must already have been copied into
    /// RAM by [`crate::Bus::load_exe_payload`].
    pub fn seed_from_exe(&mut self, initial_pc: u32, initial_gp: u32, initial_sp: Option<u32>) {
        self.cursor = Cursor::default();
        self.pc = initial_pc;
        // The real BIOS Exec path flushes the I-cache before entering a
        // newly loaded executable and leaves BIU_CONFIG in its normal
        // 0x0001_E988 state. Direct side-loading bypasses that code, so
        // reproduce both observable effects here. Leaving the reset value
        // of zero would run every KSEG0 instruction uncached and add six RAM
        // bus stalls per instruction.
        self.instruction_cache.invalidate_all();
        self.cache_control = CACHE_CONTROL_BIOS_NORMAL;
        // The retail shell enables COP2 before launching an executable, and
        // games are known to rely on that inherited state. Direct EXE loading
        // bypasses the shell, so reproduce its launch contract here; otherwise
        // the first GTE transfer raises CpU and falls into an unserviceable
        // low-RAM exception path.
        self.cop0[12] |= COP0_STATUS_CU2;
        self.pending_pc = None;
        self.branch_delay_next = false;
        self.pending_load = None;
        self.committing_load = None;
        self.gte_busy_until = 0;
        self.load_shadow = None;
        self.gte_mac0_ready_at = 0;
        self.gte_mac0_stale = 0;
        self.gte_lzcr_ready_at = 0;
        self.gte_lzcr_stale = 0;
        self.gte_sxy2_write_tick = 0;
        self.gte_prev_sxy2_x = 0;
        self.gte_prev_sxy2_y = 0;
        self.gte_sxy2_from_transform = false;
        self.gte_prev_sxy2_from_transform = false;
        self.gte_sxy_write_tick = [0; 3];
        self.gte_nclip_rtpt_history = false;
        self.gte_nclip_history_tick = 0;
        self.gte_ir3_write_tick = 0;
        self.gte_prev_ir3 = 0;
        self.gte_last_mtc2_ir3 = 0;
        self.gte_mac_write_tick = 0;
        self.gte_mac_write_reg = u8::MAX;
        self.gte_mac_write_value = 0;
        self.hilo_busy_until = 0;
        self.pending_exception_pc = None;
        self.hle_exception_active = false;
        self.set_gpr(28, initial_gp);
        // PSX-EXEs with a zero SP header (common in test homebrew like
        // ps1-tests/amidog) expect the BIOS-default stack; a fresh CPU's
        // reset SP is 0, which wraps the stack into unmapped 0xFFFFFFxx
        // and crashes the side-load instantly.
        let sp = initial_sp.unwrap_or(0x801f_ff00);
        self.set_gpr(29, sp);
        // Frame pointer tracks SP on bare-metal boot so backtraces
        // look sane before main() sets up its own frame.
        self.set_gpr(30, sp);
    }

    /// Seed CPU state from a PSX-EXE header plus BIOS `Exec` arguments.
    ///
    /// Retail disc boot enters through `Exec(header, argc, argv)`,
    /// which moves `argc` into `$a0` and `argv` into `$a1` before
    /// jumping to the EXE entry point. Fast-boot paths that warm the
    /// real BIOS first must set these explicitly so stale BIOS register
    /// values do not leak into game code.
    pub fn seed_from_exe_with_args(
        &mut self,
        initial_pc: u32,
        initial_gp: u32,
        initial_sp: Option<u32>,
        argc: u32,
        argv: u32,
    ) {
        self.seed_from_exe(initial_pc, initial_gp, initial_sp);
        self.set_gpr(4, argc);
        self.set_gpr(5, argv);
    }

    /// Values a BIOS leaves in registers a program must not depend on:
    /// each `(index, value)` pair, then HI and LO.
    pub(crate) fn seed_entry_scratch(&mut self, regs: &[(u8, u32)], hi: u32, lo: u32) {
        for (index, value) in regs {
            self.set_gpr(*index, *value);
        }
        self.hi = hi;
        self.lo = lo;
    }

    /// Set `$fp` after [`Self::seed_from_exe_with_args`], for the disc boot
    /// case where the BIOS leaves it different from `$sp`.
    pub(crate) fn seed_frame_pointer(&mut self, fp: u32) {
        self.set_gpr(30, fp);
    }

    /// Test hook: mutable register file.
    #[cfg(test)]
    pub(crate) fn gprs_mut_for_test(&mut self) -> &mut [u32; 32] {
        &mut self.gprs
    }

    /// Test hook: set the PC.
    #[cfg(test)]
    pub(crate) fn set_pc_for_test(&mut self, pc: u32) {
        self.pc = pc;
    }

    /// Current program counter.
    #[inline]
    pub fn pc(&self) -> u32 {
        self.pc
    }

    /// Read a general-purpose register. `$0` always reads as zero.
    #[inline]
    pub fn gpr(&self, index: u8) -> u32 {
        self.gprs[(index & 31) as usize]
    }

    /// All 32 general-purpose registers. Useful for UI snapshots.
    #[inline]
    pub fn gprs(&self) -> &[u32; 32] {
        &self.gprs
    }

    /// COP0 register file -- System Control coprocessor state (SR, Cause,
    /// EPC, BadVAddr, …).
    #[inline]
    pub fn cop0(&self) -> &[u32; 32] {
        &self.cop0
    }

    /// HI half of the multiply/divide result register.
    #[inline]
    pub fn hi(&self) -> u32 {
        self.hi
    }

    /// LO half of the multiply/divide result register.
    #[inline]
    pub fn lo(&self) -> u32 {
        self.lo
    }

    /// Retired-instruction counter since reset.
    #[inline]
    pub fn tick(&self) -> u64 {
        self.tick
    }

    /// Snapshot emulator-owned instruction-cache refill counters.
    #[inline]
    pub fn instruction_cache_profile(&self) -> InstructionCacheProfileSnapshot {
        self.instruction_cache_profile
    }

    /// Enable or disable exact instruction-cache refill event capture.
    pub fn set_instruction_cache_event_profile_enabled(&mut self, enabled: bool) {
        self.cursor = Cursor::default();
        self.instruction_cache_event_profile_enabled = enabled;
        self.last_instruction_cache_refill = None;
    }

    /// Drain the refill produced by the most recent interpreter step.
    #[inline]
    pub fn take_instruction_cache_refill_event(&mut self) -> Option<InstructionCacheRefillEvent> {
        self.last_instruction_cache_refill.take()
    }

    /// Enable or disable CPU cycle attribution, resetting prior observations.
    pub fn set_cpu_cycle_profile_enabled(&mut self, enabled: bool) {
        self.cursor = Cursor::default();
        self.cpu_cycle_profile_enabled = enabled;
        self.cpu_cycle_profile = CpuCycleProfileSnapshot::default();
        self.cpu_wait_profile = CpuWaitProfileSnapshot::default();
        self.wait_loop = WaitLoopTracker::default();
    }

    /// True while CPU cycle attribution is being collected.
    #[inline]
    pub fn cpu_cycle_profile_enabled(&self) -> bool {
        self.cpu_cycle_profile_enabled
    }

    /// Snapshot the wait-loop and RAM-traffic counters collected with the
    /// cycle profile.
    #[inline]
    pub fn cpu_wait_profile(&self) -> CpuWaitProfileSnapshot {
        self.cpu_wait_profile
    }

    /// Snapshot emulator-owned CPU cycle attribution counters.
    #[inline]
    pub fn cpu_cycle_profile(&self) -> CpuCycleProfileSnapshot {
        self.cpu_cycle_profile
    }

    /// Enable or disable exact instruction-class profiling and reset totals.
    pub fn set_instruction_class_profile_enabled(&mut self, enabled: bool) {
        self.cursor = Cursor::default();
        self.instruction_class_profile_enabled = enabled;
        self.instruction_class_profile = InstructionClassProfileSnapshot::default();
    }

    /// Start recording scratchpad data accesses by `(pc, 32-byte line)` (needs the instruction-class profile on).
    pub fn enable_scratchpad_log(&mut self) {
        self.scratchpad_log = Some(std::collections::HashMap::new());
    }

    /// Take the scratchpad access counts recorded so far: `(pc, line)` to executions.
    pub fn take_scratchpad_log(&mut self) -> std::collections::HashMap<(u32, u16), u64> {
        self.scratchpad_log.take().unwrap_or_default()
    }

    /// Snapshot dynamic instruction-class totals.
    #[inline]
    pub fn instruction_class_profile(&self) -> InstructionClassProfileSnapshot {
        self.instruction_class_profile
    }

    /// Write a general-purpose register, enforcing the MIPS invariant
    /// that `$0` is hardwired to zero.
    ///
    /// Also implements R3000 load-delay squashing: if a load is about
    /// to commit into the same register this instruction is writing,
    /// the load's writeback is cancelled. The hardware only has one
    /// writeback port per GPR, and if the delay slot non-load-wise
    /// writes to the load's target, its value wins -- the load is lost.
    #[inline]
    fn set_gpr(&mut self, index: u8, value: u32) {
        let i = (index & 31) as usize;
        if i != 0 {
            self.gprs[i] = value;
        }
        if let Some((reg, _)) = &self.committing_load {
            if *reg == index {
                self.committing_load = None;
            }
        }
    }

    /// Fetch the 32-bit instruction word at the current PC without
    /// advancing it. Exposed for diagnostic tools; `step` uses it
    /// internally too. `&mut Bus` because some peripheral reads
    /// (CD-ROM, future DMA) mutate.
    pub fn fetch(&mut self, bus: &mut Bus) -> u32 {
        self.fetch_instruction(self.pc, bus)
    }

    #[inline]
    fn instruction_cache_enabled_at(&self, addr: u32) -> bool {
        // KUSEG (0x0000_0000..0x7FFF_FFFF) and KSEG0
        // (0x8000_0000..0x9FFF_FFFF) are cacheable. KSEG1 is the
        // explicit uncached alias and KSEG2 contains CPU control space.
        addr < 0xa000_0000 && self.cache_control & CACHE_CONTROL_IS1 != 0
    }

    #[inline(always)]
    fn fetch_instruction(&mut self, addr: u32, bus: &mut Bus) -> u32 {
        // Hit fast path: cached region, no fill streaming, no diagnostics.
        // Exactly the general path's hit case (no stall, no fill, the bus
        // told it was a hit), without its bookkeeping.
        if bus.code_stream_idle()
            && self.instruction_cache_enabled_at(addr)
            && !self.instruction_cache_event_profile_enabled
            && !bus.limit(crate::limits::ICACHE)
        {
            if let Some(instruction) = self.instruction_cache.hit(memory::to_physical(addr)) {
                bus.note_cached_fetch(true);
                bus.add_zero_cycles();
                return instruction;
            }
        }
        self.fetch_instruction_slow(addr, bus)
    }

    #[inline(never)]
    fn fetch_instruction_slow(&mut self, addr: u32, bus: &mut Bus) -> u32 {
        if let Some(word) = self.fetch_glitch.take() {
            return word;
        }
        if self.instruction_cache_event_profile_enabled {
            self.last_instruction_cache_refill = None;
        }
        let abandon = bus.streaming_fill_wait(memory::to_physical(addr));
        if abandon != 0 {
            if self.cpu_cycle_profile_enabled {
                self.cpu_cycle_profile.icache_refill_stall_cycles = self
                    .cpu_cycle_profile
                    .icache_refill_stall_cycles
                    .saturating_add(abandon as u64);
            }
            bus.add_cycles(abandon);
        }
        if !self.instruction_cache_enabled_at(addr) {
            let stalls = bus.instruction_read_stalls(addr);
            if self.cpu_cycle_profile_enabled {
                self.cpu_cycle_profile.uncached_fetch_stall_cycles = self
                    .cpu_cycle_profile
                    .uncached_fetch_stall_cycles
                    .saturating_add(stalls as u64);
            }
            bus.add_cycles(stalls);
            return bus.read_instruction32(addr);
        }
        let phys = memory::to_physical(addr);
        let iblksz =
            ((self.cache_control & CACHE_CONTROL_IBLKSZ_MASK) >> CACHE_CONTROL_IBLKSZ_SHIFT) as u8;
        if bus.limit(crate::limits::ICACHE) {
            // Limit oracle: every cached fetch hits. The cache still fills
            // (so its contents stay coherent), but no fill touches the bus.
            let (instruction, _, _) = self.instruction_cache.fetch(phys, iblksz, bus, false);
            bus.note_cached_fetch(true);
            return instruction;
        }
        let (instruction, fill, refill) = self.instruction_cache.fetch(
            phys,
            iblksz,
            bus,
            self.instruction_cache_event_profile_enabled,
        );
        bus.note_cached_fetch(fill.words == 0 && abandon == 0);
        let filled_words = fill.words;
        let streaming = self.cache_control & CACHE_CONTROL_NOSTR == 0;
        let stalls = bus.icache_fill_stalls(phys, fill.words, fill.lead_words, streaming);
        if filled_words != 0 {
            self.instruction_cache_profile.refill_events = self
                .instruction_cache_profile
                .refill_events
                .saturating_add(1);
            self.instruction_cache_profile.refill_words = self
                .instruction_cache_profile
                .refill_words
                .saturating_add(filled_words as u64);
            self.instruction_cache_profile.refill_stall_cycles = self
                .instruction_cache_profile
                .refill_stall_cycles
                .saturating_add(stalls as u64);
        }
        if self.cpu_cycle_profile_enabled {
            self.cpu_cycle_profile.icache_refill_stall_cycles = self
                .cpu_cycle_profile
                .icache_refill_stall_cycles
                .saturating_add(stalls as u64);
        }
        if self.instruction_cache_event_profile_enabled {
            self.last_instruction_cache_refill = refill.map(|event| InstructionCacheRefillEvent {
                fetch_pc: addr,
                cache_set: event.set,
                incoming_line: event.incoming_line,
                incoming_tag: event.incoming_tag,
                victim_line: event.victim_line,
                victim_tag: event.victim_tag,
                victim_valid_mask: event.victim_valid_mask,
                miss_kind: if event.tag_miss {
                    InstructionCacheMissKind::Tag
                } else {
                    InstructionCacheMissKind::InvalidWord
                },
                fill_words: event.fill_words,
                stall_cycles: stalls,
            });
        }
        bus.add_cycles(stalls);
        instruction
    }

    /// [`Cpu::fetch_instruction_slow`] for a fetch the batch loop knows is a
    /// miss of a cached main-RAM word (no fetch glitch armed, no profiler or
    /// limit oracle on, the cache enabled): the wait on a fill still
    /// streaming, the line fill and its stall.
    #[inline(never)]
    fn fetch_miss(&mut self, addr: u32, bus: &mut Bus) -> u32 {
        let phys = memory::to_physical(addr);
        let abandon = bus.streaming_fill_wait(phys);
        if abandon != 0 {
            bus.add_cycles(abandon);
        }
        let iblksz =
            ((self.cache_control & CACHE_CONTROL_IBLKSZ_MASK) >> CACHE_CONTROL_IBLKSZ_SHIFT) as u8;
        let (instruction, fill) =
            self.instruction_cache
                .fill_miss(phys, iblksz, bus.ram_line(phys as usize));
        bus.note_cached_fetch(false);
        let streaming = self.cache_control & CACHE_CONTROL_NOSTR == 0;
        let stalls = bus.icache_fill_stalls(phys, fill.words, fill.lead_words, streaming);
        self.instruction_cache_profile.refill_events = self
            .instruction_cache_profile
            .refill_events
            .saturating_add(1);
        self.instruction_cache_profile.refill_words = self
            .instruction_cache_profile
            .refill_words
            .saturating_add(fill.words as u64);
        self.instruction_cache_profile.refill_stall_cycles = self
            .instruction_cache_profile
            .refill_stall_cycles
            .saturating_add(stalls as u64);
        bus.add_cycles(stalls);
        instruction
    }

    #[inline]
    fn instruction_address_is_executable(addr: u32) -> bool {
        if addr >= 0xc000_0000 {
            return false;
        }
        let phys = memory::to_physical(addr);
        phys < memory::ram::MIRROR_END
            || (memory::bios::BASE..memory::bios::BASE + memory::bios::SIZE as u32).contains(&phys)
    }

    #[inline]
    fn profiled_data_access(&self, instr: u32) -> Option<ProfiledDataAccess> {
        let opcode = ((instr >> 26) & 0x3f) as u8;
        let is_load = matches!(
            opcode,
            0x20 | 0x21 | 0x22 | 0x23 | 0x24 | 0x25 | 0x26 | 0x32
        );
        let is_store = matches!(opcode, 0x28 | 0x29 | 0x2a | 0x2b | 0x2e | 0x3a);
        if !is_load && !is_store {
            return None;
        }

        let base = ((instr >> 21) & 0x1f) as u8;
        let offset = (instr as i16) as i32 as u32;
        let address = self.gpr(base).wrapping_add(offset);
        let physical = memory::to_physical(address);
        if physical < memory::ram::MIRROR_END {
            return Some(if is_load {
                ProfiledDataAccess::RamLoad {
                    stack_relative: base == 29,
                }
            } else {
                ProfiledDataAccess::RamStore
            });
        }
        if (memory::scratchpad::BASE..memory::scratchpad::BASE + memory::scratchpad::SIZE as u32)
            .contains(&physical)
        {
            return Some(ProfiledDataAccess::Other);
        }
        if (memory::expansion1::BASE..memory::bios::BASE).contains(&physical) {
            return Some(ProfiledDataAccess::Mmio);
        }
        Some(ProfiledDataAccess::Other)
    }

    fn profile_instruction_class(&mut self, pc: u32, instr: u32, in_delay_slot: bool) {
        let opcode = ((instr >> 26) & 0x3f) as u8;
        let funct = (instr & 0x3f) as u8;
        let base = ((instr >> 21) & 0x1f) as u8;
        let is_load = matches!(opcode, 0x20..=0x26 | 0x32);
        let is_store = matches!(opcode, 0x28 | 0x29 | 0x2a | 0x2b | 0x2e | 0x3a);
        let is_control_flow =
            matches!(opcode, 0x01..=0x07) || (opcode == 0 && matches!(funct, 0x08 | 0x09));
        let profile = &mut self.instruction_class_profile;

        macro_rules! increment {
            ($field:ident) => {
                profile.$field = profile.$field.saturating_add(1)
            };
        }

        increment!(instructions);
        if instr == 0 {
            increment!(nops);
        }
        if in_delay_slot {
            increment!(delay_slot_instructions);
            if instr == 0 {
                increment!(delay_slot_nops);
            }
            if is_load {
                increment!(delay_slot_loads);
            }
            if is_store {
                increment!(delay_slot_stores);
            }
            if is_control_flow {
                increment!(delay_slot_control_flow);
            }
        }

        match opcode {
            0x20 | 0x24 => increment!(byte_loads),
            0x21 | 0x25 => increment!(halfword_loads),
            0x22 | 0x26 => increment!(unaligned_loads),
            0x23 | 0x32 => increment!(word_loads),
            0x28 => increment!(byte_stores),
            0x29 => increment!(halfword_stores),
            0x2a | 0x2e => increment!(unaligned_stores),
            0x2b | 0x3a => increment!(word_stores),
            _ => {}
        }

        if is_load || is_store {
            let offset = (instr as i16) as i32 as u32;
            let address = self.gprs[(base & 31) as usize].wrapping_add(offset);
            let physical = memory::to_physical(address);
            if physical < memory::ram::MIRROR_END {
                increment!(ram_accesses);
            } else if !(0xa000_0000..0xc000_0000).contains(&address)
                && (memory::scratchpad::BASE
                    ..memory::scratchpad::BASE + memory::scratchpad::SIZE as u32)
                    .contains(&physical)
            {
                increment!(scratchpad_accesses);
                if let Some(log) = self.scratchpad_log.as_mut() {
                    let line = ((physical - memory::scratchpad::BASE) >> 5) as u16;
                    *log.entry((pc, line)).or_insert(0) += 1;
                }
            } else if (memory::expansion1::BASE..memory::bios::BASE).contains(&physical) {
                increment!(mmio_accesses);
            } else {
                increment!(other_accesses);
            }
            if base == 29 {
                if is_load {
                    increment!(sp_relative_loads);
                } else {
                    increment!(sp_relative_stores);
                }
            }
        }

        match opcode {
            0x02 => increment!(direct_jumps),
            0x03 => increment!(jal),
            0x01 | 0x04..=0x07 => increment!(conditional_branches),
            0x0f => increment!(lui),
            0x12 => {
                if instr & (1 << 25) != 0 {
                    increment!(gte_commands);
                } else {
                    increment!(gte_register_transfers);
                }
            }
            0 => match funct {
                0x09 => increment!(jalr),
                0x18 | 0x19 => increment!(multiply),
                0x1a | 0x1b => increment!(divide),
                _ => {}
            },
            _ => {}
        }
    }

    /// Wait-loop detector and RAM-traffic count; see
    /// [`CpuWaitProfileSnapshot`]. Runs only while the cycle profile is on,
    /// after the instruction retired and `self.pc` holds the next PC.
    fn observe_wait_loop(
        &mut self,
        instr: u32,
        pc: u32,
        taken_branch: Option<u32>,
        access: Option<ProfiledDataAccess>,
    ) {
        let opcode = (instr >> 26) & 0x3f;
        let base = (instr >> 21) & 0x1f;
        if matches!(opcode, 0x28 | 0x29 | 0x2a | 0x2b | 0x2e | 0x3a) && base != 29 {
            self.wait_loop.stored = true;
        }
        match access {
            Some(ProfiledDataAccess::RamLoad { .. }) => {
                self.cpu_wait_profile.ram_loads = self.cpu_wait_profile.ram_loads.saturating_add(1);
            }
            Some(ProfiledDataAccess::RamStore) => {
                self.cpu_wait_profile.ram_stores =
                    self.cpu_wait_profile.ram_stores.saturating_add(1);
            }
            Some(ProfiledDataAccess::Mmio) => self.wait_loop.polled_io = true,
            Some(ProfiledDataAccess::Other) | None => {}
        }
        let Some(target) = taken_branch else {
            return;
        };
        // `pc` is the delay slot; an exception may have redirected past the
        // branch, which ends any loop in progress. Forward branches (an `if`
        // inside the loop body) and calls leave it armed; only the loop's
        // own backward branch closes an iteration.
        if self.pc != target {
            self.wait_loop.armed = false;
            return;
        }
        if target > pc {
            return;
        }
        if pc - target > WAIT_LOOP_MAX_SPAN {
            self.wait_loop.armed = false;
            return;
        }
        let tracker = self.wait_loop;
        if tracker.armed && tracker.target == target && !tracker.stored {
            let spent = self.cpu_cycle_profile.delta_since(tracker.start);
            let bucket = if tracker.polled_io {
                &mut self.cpu_wait_profile.hardware_poll
            } else {
                &mut self.cpu_wait_profile.memory_poll
            };
            *bucket = bucket.saturating_add(spent);
        }
        self.wait_loop = WaitLoopTracker {
            armed: true,
            target,
            stored: false,
            polled_io: false,
            start: self.cpu_cycle_profile,
        };
    }

    #[inline]
    fn record_execution_stalls(
        &mut self,
        instr: u32,
        access: Option<ProfiledDataAccess>,
        stalls: u64,
    ) {
        if stalls == 0 {
            return;
        }
        match access {
            Some(ProfiledDataAccess::RamLoad { stack_relative }) => {
                self.cpu_cycle_profile.ram_load_stall_cycles = self
                    .cpu_cycle_profile
                    .ram_load_stall_cycles
                    .saturating_add(stalls);
                if stack_relative {
                    self.cpu_cycle_profile.stack_ram_load_stall_cycles = self
                        .cpu_cycle_profile
                        .stack_ram_load_stall_cycles
                        .saturating_add(stalls);
                }
            }
            Some(ProfiledDataAccess::RamStore) => {
                self.cpu_cycle_profile.ram_store_stall_cycles = self
                    .cpu_cycle_profile
                    .ram_store_stall_cycles
                    .saturating_add(stalls);
            }
            Some(ProfiledDataAccess::Mmio) => {
                self.cpu_cycle_profile.mmio_stall_cycles = self
                    .cpu_cycle_profile
                    .mmio_stall_cycles
                    .saturating_add(stalls);
            }
            Some(ProfiledDataAccess::Other) => {
                self.cpu_cycle_profile.other_stall_cycles = self
                    .cpu_cycle_profile
                    .other_stall_cycles
                    .saturating_add(stalls);
            }
            None => {
                let opcode = ((instr >> 26) & 0x3f) as u8;
                let special = opcode == 0;
                let function = (instr & 0x3f) as u8;
                if opcode == 0x12 && instr & (1 << 25) != 0 {
                    self.cpu_cycle_profile.gte_busy_stall_cycles = self
                        .cpu_cycle_profile
                        .gte_busy_stall_cycles
                        .saturating_add(stalls);
                } else if special && matches!(function, 0x10 | 0x12) {
                    self.cpu_cycle_profile.muldiv_interlock_stall_cycles = self
                        .cpu_cycle_profile
                        .muldiv_interlock_stall_cycles
                        .saturating_add(stalls);
                } else {
                    self.cpu_cycle_profile.other_stall_cycles = self
                        .cpu_cycle_profile
                        .other_stall_cycles
                        .saturating_add(stalls);
                }
            }
        }
    }

    #[inline]
    fn read_cache_control(&self) -> u32 {
        // Bits 6 and 10 are hardwired zero on retail hardware.
        self.cache_control & !((1 << 6) | (1 << 10))
    }

    /// Report a bus-reconfiguring action to the cache-control / DMA tripwire
    /// and, in inject mode, arm the fetch glitch. Block execution is turned
    /// off from then on, so every fetch goes through `fetch_instruction`.
    #[inline]
    fn cc_dma_event(&mut self, bus: &mut Bus, event: CcDmaEvent) {
        if let Some(word) = bus.cc_dma_check(self.pc, event) {
            self.fetch_glitch = Some(word);
            self.set_block_cache_enabled(false);
        }
    }

    #[inline]
    fn write_cache_control(&mut self, value: u32, bus: &mut Bus) {
        let new = value & !((1 << 6) | (1 << 10));
        self.cc_dma_event(
            bus,
            CcDmaEvent::CacheControl {
                old: self.cache_control,
                new,
            },
        );
        self.cache_control = new;
    }

    #[inline]
    fn cache_control_lane(addr: u32) -> Option<u32> {
        addr.checked_sub(memory::cache_control::ADDR)
            .filter(|offset| *offset < 4)
    }

    #[inline]
    fn read_byte(&self, addr: u32, bus: &mut Bus) -> u8 {
        if let Some(offset) = Self::cache_control_lane(addr) {
            return (self.read_cache_control() >> (offset * 8)) as u8;
        }
        bus.read8(addr)
    }

    #[inline]
    fn read_half(&self, addr: u32, bus: &mut Bus) -> u16 {
        if let Some(offset) = Self::cache_control_lane(addr) {
            return (self.read_cache_control() >> (offset * 8)) as u16;
        }
        bus.read16(addr)
    }

    #[inline]
    fn read_word(&self, addr: u32, bus: &mut Bus) -> u32 {
        if addr == memory::cache_control::ADDR {
            return self.read_cache_control();
        }
        if self.cache_isolated() && self.cache_control & CACHE_CONTROL_IS1 != 0 {
            return if self.cache_control & CACHE_CONTROL_TAG != 0 {
                self.instruction_cache.read_tag(memory::to_physical(addr))
            } else {
                self.instruction_cache.read_data(memory::to_physical(addr))
            };
        }
        bus.read32(addr)
    }

    #[inline]
    fn write_word(&mut self, addr: u32, value: u32, bus: &mut Bus) {
        if addr == memory::cache_control::ADDR {
            self.write_cache_control(value, bus);
            return;
        }
        if self.cache_isolated() {
            if self.cache_control & CACHE_CONTROL_IS1 != 0 {
                if self.cache_control & CACHE_CONTROL_TAG != 0 {
                    self.instruction_cache
                        .write_tag(memory::to_physical(addr), value);
                } else {
                    self.instruction_cache
                        .write_data(memory::to_physical(addr), value);
                }
            }
            return;
        }
        bus.cpu_write32(addr, value);
    }

    #[inline]
    fn write_byte(&mut self, addr: u32, value: u32, bus: &mut Bus) {
        if let Some(offset) = Self::cache_control_lane(addr) {
            let shift = offset * 8;
            let merged = (self.read_cache_control() & !(0xff << shift)) | ((value & 0xff) << shift);
            self.write_cache_control(merged, bus);
            return;
        }
        if !self.cache_isolated() {
            bus.cpu_write8(addr, value);
        }
    }

    #[inline]
    fn write_half(&mut self, addr: u32, value: u32, bus: &mut Bus) {
        if let Some(offset) = Self::cache_control_lane(addr) {
            let shift = offset * 8;
            let merged =
                (self.read_cache_control() & !(0xffff << shift)) | ((value & 0xffff) << shift);
            self.write_cache_control(merged, bus);
            return;
        }
        if !self.cache_isolated() {
            bus.cpu_write16(addr, value);
        }
    }

    #[inline]
    fn charge_read(&self, bus: &mut Bus, addr: u32, width: AccessWidth) {
        if !self.cache_isolated() || Self::cache_control_lane(addr).is_some() {
            if Self::limit_free_read(bus, addr) {
                return;
            }
            // Ablation `spram`: a scratchpad load is charged as a main-RAM load.
            let charged = if bus.limit(crate::limits::SPRAM)
                && (memory::scratchpad::BASE
                    ..memory::scratchpad::BASE + memory::scratchpad::SIZE as u32)
                    .contains(&memory::to_physical(addr))
            {
                0x8000_1000
            } else {
                addr
            };
            let stalls = bus.cpu_read_stalls(charged, width);
            if bus.limits.logs_data() {
                let phys = memory::to_physical(addr);
                if phys < memory::ram::MIRROR_END || charged != addr {
                    // Scratchpad lines are logged at their own addresses while `spram` prices them.
                    bus.limits.log_data(phys, stalls);
                }
            }
            if crate::timers::Timers::contains(memory::to_physical(addr)) {
                bus.add_root_counter_read_stalls(addr, stalls);
            } else {
                bus.add_cycles(stalls);
            }
        }
    }

    /// Limit oracles `ram` and `mmio`: a data read that costs only its
    /// issue cycle.
    #[inline]
    fn limit_free_read(bus: &Bus, addr: u32) -> bool {
        let phys = memory::to_physical(addr);
        (bus.limit(crate::limits::RAM) && phys < memory::ram::MIRROR_END)
            || bus.limits.fast_data_hit(phys)
            || (bus.limit(crate::limits::MMIO) && Self::polled_status_register(phys))
    }

    /// GPUSTAT and the interrupt, DMA and timer registers: what guest wait
    /// loops poll.
    fn polled_status_register(phys: u32) -> bool {
        (0x1f80_1070..=0x1f80_10ff).contains(&phys)
            || crate::timers::Timers::contains(phys)
            || (0x1f80_1814..0x1f80_1818).contains(&phys)
    }

    /// SWL/SWR are emulated as read-merge-write, but main RAM does not see a
    /// read: the memory controller writes the selected byte lanes. hwtest
    /// v1.22 record `0xCD` (64 `swl; swr` pairs) reads 266 cycles on silicon,
    /// the cost of 128 ordinary stores, where charging a load for each read
    /// 902. Other buses keep the load charge until something measures them.
    fn charge_unaligned_store_read(&self, bus: &mut Bus, aligned: u32) {
        if !Self::is_cpu_local_memory(aligned) {
            self.charge_read(bus, aligned, AccessWidth::Word);
        }
    }

    /// Main RAM or scratchpad, through any segment.
    fn is_cpu_local_memory(addr: u32) -> bool {
        let phys = memory::to_physical(addr);
        phys < memory::ram::MIRROR_END
            || (memory::scratchpad::BASE
                ..memory::scratchpad::BASE + memory::scratchpad::SIZE as u32)
                .contains(&phys)
    }

    /// Lane-steering cycles for a partial LWL/LWR. They were fitted to the
    /// unaligned SPU word probe (38.94 cycles for the pair on a 16-bit bus).
    /// Main RAM shows none: hwtest v1.22 record `0xCC` (64 `lwl; lwr` pairs)
    /// reads 901 cycles on silicon, two plain seven-cycle loads each.
    fn unaligned_lane_cycles(addr: u32, cycles: u32) -> u32 {
        if Self::is_cpu_local_memory(addr) {
            0
        } else {
            cycles
        }
    }

    /// Read only the byte lanes consumed by LWL. The external bus does not
    /// blindly perform a 32-bit transaction for a partial-word opcode: this
    /// is observable on the SPU's 16-bit register bus. Partial forms have one
    /// extra lane-steering cycle beyond the selected byte/half/word access.
    fn read_lwl_lanes(&self, addr: u32, bus: &mut Bus) -> u32 {
        let aligned = addr & !3;
        match addr & 3 {
            0 => {
                self.charge_read(bus, aligned, AccessWidth::Byte);
                bus.add_cycles(Self::unaligned_lane_cycles(aligned, 1));
                bus.read8(aligned) as u32
            }
            1 => {
                self.charge_read(bus, aligned, AccessWidth::Half);
                bus.add_cycles(Self::unaligned_lane_cycles(aligned, 1));
                bus.read16(aligned) as u32
            }
            2 => {
                self.charge_read(bus, aligned, AccessWidth::Word);
                bus.add_cycles(Self::unaligned_lane_cycles(aligned, 1));
                bus.read16(aligned) as u32 | ((bus.read8(aligned + 2) as u32) << 16)
            }
            _ => {
                self.charge_read(bus, aligned, AccessWidth::Word);
                bus.read32(aligned)
            }
        }
    }

    /// Mirror of [`Self::read_lwl_lanes`] for LWR. Returned bytes retain
    /// their aligned-word bit positions so the architectural merge formula
    /// below remains identical to the R3000 truth table.
    fn read_lwr_lanes(&self, addr: u32, bus: &mut Bus) -> u32 {
        let aligned = addr & !3;
        match addr & 3 {
            0 => {
                self.charge_read(bus, aligned, AccessWidth::Word);
                bus.read32(aligned)
            }
            1 => {
                self.charge_read(bus, aligned, AccessWidth::Word);
                // The R3000's right-merge path has a two-cycle lane-steering
                // penalty. Together with LWL's one cycle this reproduces the
                // 38.94-cycle unaligned SPU word measured on silicon.
                bus.add_cycles(Self::unaligned_lane_cycles(aligned, 2));
                ((bus.read8(aligned + 1) as u32) << 8) | ((bus.read16(aligned + 2) as u32) << 16)
            }
            2 => {
                self.charge_read(bus, aligned + 2, AccessWidth::Half);
                bus.add_cycles(Self::unaligned_lane_cycles(aligned, 2));
                (bus.read16(aligned + 2) as u32) << 16
            }
            _ => {
                self.charge_read(bus, aligned + 3, AccessWidth::Byte);
                bus.add_cycles(Self::unaligned_lane_cycles(aligned, 2));
                (bus.read8(aligned + 3) as u32) << 24
            }
        }
    }

    /// Execute one instruction. Production hot path -- does NOT
    /// allocate an `InstructionRecord` (404 bytes returned by value
    /// per call accounted for ~10% of frontend frame time before
    /// this gate). Use [`Cpu::step_traced`] when you actually need
    /// the post-retirement register snapshot (parity tests, the
    /// debug-UI single-step button).
    #[inline]
    pub fn step(&mut self, bus: &mut Bus) -> Result<(), ExecutionError> {
        self.execute_one::<false>(bus).map(|_| ())
    }

    /// Execute up to `max_steps` instructions and return how many ran.
    /// Stops after the first instruction that ends at or past bus cycle
    /// `until_cycle`, or for which `stop_after` returns `true`. The same as
    /// [`Cpu::step`] in a loop with those checks after each instruction,
    /// but one call for the whole run, so the interpreter's setup is paid
    /// once, and runs of register-only instructions between two events
    /// execute as one batch (see `cpu/block.rs`).
    ///
    /// `stop_after` must only look at bus state other than the clock
    /// (interrupt counts, telemetry, pad polls): inside such a batch
    /// nothing else changes, so it is checked after every instruction that
    /// could change it rather than after every instruction. Put clock
    /// limits in `until_cycle`. Stops early, with the count so far, on an
    /// execution error.
    #[inline]
    pub fn run(
        &mut self,
        bus: &mut Bus,
        max_steps: u64,
        until_cycle: u64,
        mut stop_after: impl FnMut(&Bus) -> bool,
    ) -> (u64, Result<(), ExecutionError>) {
        let mut steps = 0;
        // The batch that just ran ended at the clock limit: another started
        // now would run nothing, so the step comes first.
        let mut after_limit = false;
        while steps < max_steps {
            // A waiting HLE call retried with nothing else happening is
            // charged without re-running the call; same instructions, same
            // cycles, same stop point (see `skip_hle_wait_stepwise`).
            let (skipped, stop) = self.skip_hle_wait_stepwise(bus, max_steps - steps, &mut |bus| {
                bus.cycles() >= until_cycle || stop_after(bus)
            });
            steps += skipped;
            if stop {
                break;
            }
            if skipped != 0 {
                continue;
            }
            if !bus.limits.configured() && !after_limit {
                let ran = self.run_fast(bus, max_steps - steps, until_cycle);
                if ran != 0 {
                    steps += ran;
                    after_limit = self.blocks.ended_at_limit;
                    // A run's last access can take the clock to the limit.
                    if bus.cycles() >= until_cycle || stop_after(bus) {
                        break;
                    }
                    continue;
                }
            }
            after_limit = false;
            if let Err(error) = self.execute_one::<true>(bus) {
                return (steps, Err(error));
            }
            steps += 1;
            if bus.cycles() >= until_cycle || stop_after(bus) {
                break;
            }
        }
        (steps, Ok(()))
    }

    /// Execute one instruction and return a full register snapshot
    /// after retirement. Allocates 404 bytes per call.
    #[inline]
    pub fn step_traced(&mut self, bus: &mut Bus) -> Result<InstructionRecord, ExecutionError> {
        let outcome = self.execute_one::<false>(bus)?;
        let (cop2_data, cop2_ctl) = self.snapshot_cop2();
        Ok(InstructionRecord {
            // Trace records report bus cycles; `self.tick` keeps counting
            // retired instructions for diagnostics.
            tick: bus.cycles(),
            pc: outcome.record_pc,
            instr: outcome.record_instr,
            gprs: self.gprs,
            cop2_data,
            cop2_ctl,
        })
    }

    /// Execute one instruction. Returns the data needed to build an
    /// `InstructionRecord` if the caller wants one -- `pc` and `instr`
    /// at retirement (these differ between the HLE-BIOS shortcut
    /// and the normal interpreter path). Both `step` and
    /// `step_traced` go through here, so the interpreter logic
    /// stays in one place.
    #[inline(always)]
    ///
    /// `CACHED`: run from the decoded-block cache where it applies
    /// ([`Cpu::run`]'s single steps between batches). Callers that step one
    /// instruction at a time from outside ([`Cpu::step`]) gain nothing from
    /// a block entered for one op, and use the plain interpreter; stepping
    /// that way leaves any block, so the cursor is dropped.
    fn execute_one<const CACHED: bool>(
        &mut self,
        bus: &mut Bus,
    ) -> Result<ExecutedInstruction, ExecutionError> {
        if CACHED && !bus.limits.configured() {
            return self.execute_one_cached(bus);
        }
        if !CACHED {
            self.cursor.block = 0;
        }
        if !bus.limits.tracks_pc() {
            return self.execute_one_inner(bus);
        }
        // Limit oracles with code ranges: free ranges freeze the clock for
        // the instruction; wait and profile ranges count what it charged.
        let pc = self.pc;
        bus.limits.begin_instruction(pc);
        let cycles_before = bus.cycles();
        let skipped_before = bus.limits.skipped_cycles;
        let profile_before = self.cpu_cycle_profile;
        let outcome = self.execute_one_outlined(bus);
        let charged = bus.cycles().saturating_sub(cycles_before);
        let skipped = bus.limits.skipped_cycles - skipped_before;
        if bus.limits.end_instruction(pc, charged, skipped) && self.cpu_cycle_profile_enabled {
            let d = self.cpu_cycle_profile.delta_since(profile_before);
            bus.limits.add_wait_stalls([
                d.icache_refill_stall_cycles,
                d.ram_load_stall_cycles,
                d.ram_store_stall_cycles,
                d.mmio_stall_cycles,
                d.gte_busy_stall_cycles,
                d.muldiv_interlock_stall_cycles,
            ]);
        }
        outcome
    }

    /// One instruction, from the current decoded block when the PC is where
    /// the block continues, or from a block entered here; otherwise the
    /// plain interpreter. See `cpu/block.rs`.
    #[inline(always)]
    fn execute_one_cached(&mut self, bus: &mut Bus) -> Result<ExecutedInstruction, ExecutionError> {
        let pc = self.pc;
        if self.cursor.block == 0 || self.cursor.pc != pc {
            self.cursor.block = 0;
            if !(self.block_entry_ok() && self.enter_block(bus, pc)) {
                return self.execute_one_inner(bus);
            }
        }
        let cursor = self.cursor;
        let op = self.blocks.block(cursor.block - 1).ops[cursor.op as usize];
        if op.flags & block::op_flags::LAST != 0 {
            self.cursor.block = 0;
        } else {
            self.cursor.op += 1;
            self.cursor.pc = pc.wrapping_add(4);
        }
        let result = self.execute_block_op(bus, pc, op);
        // A store may have written the cache-control register, or (in the
        // HLE kernel area) put a trap word under a later op.
        if op.class == OpClass::Store
            && (self.cache_control != cursor.cache_control
                || self.blocks.block(cursor.block - 1).in_kernel())
        {
            self.cursor.block = 0;
        }
        result
    }

    /// Run one op of a block: the interpreter's step for a fetch that is a
    /// plain cache hit (see [`Cpu::block_entry_ok`]), outside the HLE
    /// kernel area, with the word taken from the block.
    #[inline(always)]
    fn execute_block_op(
        &mut self,
        bus: &mut Bus,
        pc: u32,
        op: DecodedOp,
    ) -> Result<ExecutedInstruction, ExecutionError> {
        if bus.external_interrupt_pending() {
            self.irq_line_high_steps = self.irq_line_high_steps.saturating_add(1);
        }
        let gte_irq_taken_after = self.gte_irq_hazard(pc, bus);
        Self::block_fetch(bus, pc);
        self.execute_fetched(bus, pc, op.word, gte_irq_taken_after)
    }

    /// [`Self::execute_one_inner`] kept out of line, for the limit-oracle
    /// path, so only the hot loops carry an inlined copy.
    #[inline(never)]
    fn execute_one_outlined(
        &mut self,
        bus: &mut Bus,
    ) -> Result<ExecutedInstruction, ExecutionError> {
        self.execute_one_inner(bus)
    }

    #[inline(always)]
    fn execute_one_inner(&mut self, bus: &mut Bus) -> Result<ExecutedInstruction, ExecutionError> {
        // Diagnostic only -- track how many steps the IRQ pin was high.
        // We deliberately do NOT mirror the pin into `cop0[13].IP[2]`:
        // CAUSE is only written at exception entry, never live-updated, so
        // software `mfc0 v0, $13` reads see only what the last exception
        // stored. Mirroring the live pin would surface as IP[2]=1 in
        // syscall handlers' CAUSE reads (gate-pinned; the console's
        // behaviour is unmeasured).
        if bus.external_interrupt_pending() {
            self.irq_line_high_steps = self.irq_line_high_steps.saturating_add(1);
        }

        // HLE BIOS: when enabled (only for side-loaded EXEs, never
        // for parity), intercept jumps into the BIOS dispatcher
        // addresses 0xA0 / 0xB0 / 0xC0. The caller's trampoline has
        // already loaded `$t1` with the function number and parked
        // the return address in `$ra`.
        // Both HLE hooks live in the kernel's first 64 KiB (the A0/B0/C0
        // vectors, the exception-return stub, and trap words written there);
        // `hle_bios::dispatch` answers `None` everywhere else.
        if bus.hle_bios_enabled && memory::to_physical(self.pc) < 0x1_0000 {
            if self.hle_exception_active
                && memory::to_physical(self.pc)
                    == memory::to_physical(crate::hle_bios::EXCEPTION_RETURN_STUB)
            {
                let record_pc = self.pc;
                self.finish_hle_exception(bus);
                bus.tick(2);
                if self.cpu_cycle_profile_enabled {
                    self.cpu_cycle_profile.issue_cycles =
                        self.cpu_cycle_profile.issue_cycles.saturating_add(2);
                }
                self.tick += 1;
                return Ok(ExecutedInstruction {
                    record_pc,
                    record_instr: 0,
                });
            }
            let ra = self.gpr(31);
            let hle_cycles_before = bus.cycles();
            if let Some(out) = crate::hle_bios::dispatch(self.pc, bus, &mut self.gprs) {
                if out.outcome == crate::hle_bios::Outcome::Unimplemented && bus.hle_strict() {
                    return Err(ExecutionError::HleUnimplemented {
                        table: out.table.letter(),
                        func: out.func,
                        name: crate::hle_bios::function_name(out.table, out.func),
                        ra,
                    });
                }
                // A(44h) FlushCache normally executes the BIOS's isolated
                // tag-clear loop, and the HLE kernel may have rewritten guest
                // code. HLE skips the loop, so preserve the
                // architectural result here.
                if out.flush_icache {
                    self.instruction_cache.invalidate_all();
                }
                if out.table == crate::hle_bios::Table::A && out.func == 0x44 {
                    self.cc_dma_event(
                        bus,
                        CcDmaEvent::HleFlushCache {
                            ra,
                            cc: self.cache_control,
                        },
                    );
                }
                if let Some(v0) = out.v0 {
                    self.set_gpr(2, v0);
                }
                self.pc = out.next_pc;
                self.pending_pc = None;
                self.branch_delay_next = false;
                self.pending_load = None;
                self.committing_load = None;
                bus.tick(out.cycles);
                if self.cpu_cycle_profile_enabled {
                    self.cpu_cycle_profile.issue_cycles =
                        self.cpu_cycle_profile.issue_cycles.saturating_add(2);
                    self.cpu_cycle_profile.other_stall_cycles =
                        self.cpu_cycle_profile.other_stall_cycles.saturating_add(
                            bus.cycles()
                                .saturating_sub(hle_cycles_before.saturating_add(2)),
                        );
                }
                self.tick += 1;
                let record_pc = self.pc;
                // A waiting HLE call (WaitEvent, gpu_sync) is retried from
                // the same PC; take pending interrupts between attempts, as
                // the retail wait loops do, or nothing could end the wait.
                if out.retry {
                    if self.cpu_cycle_profile_enabled {
                        self.cpu_wait_profile.hle_wait_cycles = self
                            .cpu_wait_profile
                            .hle_wait_cycles
                            .saturating_add(bus.cycles().saturating_sub(hle_cycles_before));
                    }
                    bus.drain_scheduler_events_post_op();
                    if self.should_take_interrupt(bus) {
                        self.enter_exception(ExceptionCode::Interrupt, self.pc, false);
                        self.pc = self
                            .pending_exception_pc
                            .take()
                            .expect("enter_exception staged a vector");
                    }
                }
                return Ok(ExecutedInstruction {
                    record_pc,
                    record_instr: 0,
                });
            }
        }

        let pc_before = self.pc;
        let gte_irq_taken_after = self.gte_irq_hazard(pc_before, bus);
        if pc_before & 3 != 0 || !Self::instruction_address_is_executable(pc_before) {
            // The PS1 scratchpad is the repurposed data cache and cannot
            // supply instructions. Reject it (and every other unmapped
            // instruction address) before consulting the I-cache, otherwise
            // an emulator-only scratchpad code kernel can appear to work.
            let in_delay_slot = self.pending_pc.is_some() || self.branch_delay_next;
            self.branch_delay_next = false;
            self.cop0[8] = pc_before;
            let code = if pc_before & 3 != 0 {
                ExceptionCode::AddressErrorLoad
            } else {
                ExceptionCode::InstructionBusError
            };
            self.enter_exception(code, pc_before, in_delay_slot);
            self.stage_hle_unresolved_exception(bus);
            self.pending_pc = None;
            self.branch_delay_next = false;
            if let Some((reg, value)) = self.pending_load.take() {
                let index = (reg & 31) as usize;
                if index != 0 {
                    self.gprs[index] = value;
                }
            }
            self.committing_load = None;
            if self.instruction_cache_event_profile_enabled {
                self.last_instruction_cache_refill = None;
            }
            self.pc = self
                .pending_exception_pc
                .take()
                .expect("instruction fetch fault staged an exception vector");
            bus.tick(2);
            return Ok(ExecutedInstruction {
                record_pc: pc_before,
                record_instr: 0,
            });
        }
        let instr = self.fetch_instruction(pc_before, bus);
        self.execute_fetched(bus, pc_before, instr, gte_irq_taken_after)
    }

    /// The back half of a step: everything after the instruction word is in
    /// hand. The interpreter's step, the block cache (`cpu/block.rs`) and the
    /// recompiler (`jit_abi`) all run an instruction through here, so its
    /// timing and state changes are written once. `pc_before` is the PC the
    /// word was fetched from and `gte_irq_taken_after` the result of
    /// [`Cpu::gte_irq_hazard`] taken before the fetch.
    #[inline(always)]
    fn execute_fetched(
        &mut self,
        bus: &mut Bus,
        pc_before: u32,
        instr: u32,
        gte_irq_taken_after: bool,
    ) -> Result<ExecutedInstruction, ExecutionError> {
        // The instruction's cycle cost is charged BEFORE the opcode runs.
        // Any MMIO reads the opcode issues (Timer counters, GPUSTAT, CDROM
        // status) therefore observe the post-issue cycle. Charging after
        // the opcode would have them observe the earlier cycle, which
        // shifts Timer 1 reads by the issue cost per memory access
        // (gate-pinned).
        let issue_cycles = if self.hides_in_load_shadow(instr, bus) {
            0
        } else {
            cycle_cost(instr)
        };
        bus.tick(issue_cycles);
        if self.cpu_cycle_profile_enabled {
            self.cpu_cycle_profile.issue_cycles = self
                .cpu_cycle_profile
                .issue_cycles
                .saturating_add(issue_cycles as u64);
        }

        // If the *previous* instruction was a branch, the current
        // instruction is its delay slot -- after retiring, PC goes to
        // the branch target instead of the usual `pc + 4`.
        let branch_after_this = self.pending_pc.take();
        let in_delay_slot = branch_after_this.is_some();
        // Architectural delay slot, taken branch or not: what Cause.BD and
        // EPC report for a fault here. `in_delay_slot` keeps meaning "a
        // taken branch redirects after this", which also gates the
        // branch-boundary interrupt check below.
        let in_branch_delay = std::mem::take(&mut self.branch_delay_next) || in_delay_slot;
        self.executing_in_branch_delay = in_branch_delay;

        if self.instruction_class_profile_enabled {
            self.profile_instruction_class(pc_before, instr, in_delay_slot);
        }

        // The load delay queued by the *previous* instruction is held
        // in `committing_load` for the duration of `execute`. The
        // delay slot itself sees the pre-load value; any `set_gpr`
        // in execute that targets the load's register will squash
        // the commit (R3000 writeback-port collision -- the
        // non-load write wins). Any new load this instruction issues
        // goes into `pending_load` and fires on the *next* call.
        self.committing_load = self.pending_load.take();

        let profiled_access = self
            .cpu_cycle_profile_enabled
            .then(|| self.profiled_data_access(instr))
            .flatten();
        let execute_cycles_before = bus.cycles();
        self.execute(instr, pc_before, in_branch_delay, bus)?;
        // The PC of a conformance hit this instruction caused (`conformance.rs`).
        #[cfg(feature = "conformance")]
        if bus.conformance_wants_pc() {
            bus.attribute_conformance(pc_before);
        }
        self.executing_in_branch_delay = false;
        self.branch_delay_next = is_branch_or_jump(instr) && self.pending_exception_pc.is_none();
        if bus.take_ram_load_from_cached_code() {
            // Every load opcode names its destination in rt.
            self.load_shadow = Some(LoadShadow {
                position: 0,
                register: ((instr >> 16) & 0x1f) as u8,
            });
        }
        if self.cpu_cycle_profile_enabled {
            self.record_execution_stalls(
                instr,
                profiled_access,
                bus.cycles().saturating_sub(execute_cycles_before),
            );
        }

        if let Some((reg, value)) = self.committing_load.take() {
            let i = (reg & 31) as usize;
            if i != 0 {
                self.gprs[i] = value;
            }
        }

        // Exception takes priority: it cancels any pending branch and
        // redirects PC to the exception vector.
        self.pc = if let Some(exc_pc) = self.pending_exception_pc.take() {
            exc_pc
        } else {
            match branch_after_this {
                Some(target) => target,
                None => self.pc.wrapping_add(4),
            }
        };
        if self.cpu_cycle_profile_enabled {
            self.observe_wait_loop(instr, pc_before, branch_after_this, profiled_access);
        }

        // Hardware-IRQ check, end-of-step. It only runs when the
        // just-retired instruction was a delay slot (gate-pinned, see the
        // module notes). Doing it after the instruction (rather than before
        // the next) means the trace record still shows the regular
        // instruction at this step, and the interrupt-vector PC shows up at
        // the *next* step.
        //
        // But BEFORE that IRQ check: drain scheduler events against
        // the POST-opcode cycle count. Otherwise peripheral events
        // whose deadline falls during this instruction's memory-
        // access cycles (the issue cost passed them, but `add_cycles` did
        // not) don't raise their IRQ bit in time for this step's check,
        // and the IRQ only dispatches at the NEXT delay slot -- a
        // consistent 5-6 instruction delay that compounds into a visible
        // drift over a long run.
        if in_delay_slot {
            bus.drain_scheduler_events_post_op();
        }
        if gte_irq_taken_after && self.pending_exception_pc.is_none() {
            // The GTE command has run; EPC stays on it, so a handler that
            // returns to EPC runs it a second time (hwtest v1.24 0xC9).
            self.should_take_interrupt_steps = self.should_take_interrupt_steps.saturating_add(1);
            self.enter_exception(ExceptionCode::Interrupt, pc_before, false);
            self.pc = self
                .pending_exception_pc
                .take()
                .expect("enter_exception staged a vector");
        } else if in_delay_slot && self.should_take_interrupt(bus) {
            self.should_take_interrupt_steps = self.should_take_interrupt_steps.saturating_add(1);
            // The IRQ is taken cleanly between instructions, not in a
            // delay slot of its own.
            self.enter_exception(ExceptionCode::Interrupt, self.pc, false);
            self.pc = self
                .pending_exception_pc
                .take()
                .expect("enter_exception staged a vector");
        }

        self.tick += 1;
        Ok(ExecutedInstruction {
            record_pc: pc_before,
            record_instr: instr,
        })
    }

    /// Snapshot all 64 GTE registers using the software-visible
    /// `MFC2`/`CFC2` accessors, so the recorded values are what a
    /// program sees. Pure read; no side effects.
    #[cfg(feature = "trace-cop2")]
    fn snapshot_cop2(&self) -> ([u32; 32], [u32; 32]) {
        let mut data = [0u32; 32];
        let mut ctl = [0u32; 32];
        for i in 0..32u8 {
            data[i as usize] = self.cop2.read_data(i);
            ctl[i as usize] = self.cop2.read_control(i);
        }
        (data, ctl)
    }

    #[cfg(not(feature = "trace-cop2"))]
    #[inline(always)]
    fn snapshot_cop2(&self) -> ([u32; 32], [u32; 32]) {
        ([0u32; 32], [0u32; 32])
    }

    /// Decode and execute a single instruction. Does not advance PC
    /// (the caller is responsible, to keep branch-delay handling
    /// localised to the branch opcodes that will add it later).
    ///
    /// `in_delay_slot` is `true` when the current instruction sits in
    /// the delay slot of a taken branch -- the SYSCALL/BREAK handlers
    /// need it to set the BD bit in `CAUSE` correctly.
    fn execute(
        &mut self,
        instr: u32,
        pc: u32,
        in_delay_slot: bool,
        bus: &mut Bus,
    ) -> Result<(), ExecutionError> {
        let opcode = ((instr >> 26) & 0x3f) as u8;
        match opcode {
            0x00 => self.dispatch_special(instr, pc, in_delay_slot, bus),
            0x01 => self.dispatch_regimm(instr, pc),
            0x02 => self.op_j(instr, pc),
            0x03 => self.op_jal(instr, pc),
            0x04 => self.op_beq(instr, pc),
            0x05 => self.op_bne(instr, pc),
            0x06 => self.op_blez(instr, pc),
            0x07 => self.op_bgtz(instr, pc),
            0x08 => self.op_addi(instr),
            0x09 => self.op_addiu(instr),
            0x0a => self.op_slti(instr),
            0x0b => self.op_sltiu(instr),
            0x0c => self.op_andi(instr),
            0x0d => self.op_ori(instr),
            0x0e => self.op_xori(instr),
            0x0f => self.op_lui(instr),
            0x10 => {
                if self.cop_instruction_usable(0) {
                    self.dispatch_cop0(instr, bus)
                } else {
                    self.raise_coprocessor_unusable(0, pc, in_delay_slot, bus)
                }
            }
            0x11 => self.dispatch_absent_coprocessor(1, pc, in_delay_slot, bus),
            0x12 => {
                if self.cop_instruction_usable(2) {
                    self.dispatch_cop2(instr, bus)
                } else {
                    self.raise_coprocessor_unusable(2, pc, in_delay_slot, bus)
                }
            }
            0x13 => self.dispatch_absent_coprocessor(3, pc, in_delay_slot, bus),
            0x20 => self.op_lb(instr, bus),
            0x21 => self.op_lh(instr, bus),
            0x22 => self.op_lwl(instr, bus),
            0x23 => self.op_lw(instr, bus),
            0x24 => self.op_lbu(instr, bus),
            0x25 => self.op_lhu(instr, bus),
            0x26 => self.op_lwr(instr, bus),
            0x28 => self.op_sb(instr, bus),
            0x29 => self.op_sh(instr, bus),
            0x2a => self.op_swl(instr, bus),
            0x2b => self.op_sw(instr, bus),
            0x2e => self.op_swr(instr, bus),
            0x30 => self.dispatch_absent_cop_memory(0, pc, in_delay_slot, bus),
            0x31 => self.dispatch_absent_cop_memory(1, pc, in_delay_slot, bus),
            0x32 => {
                if self.cop_memory_usable(2) {
                    self.op_lwc2(instr, bus)
                } else {
                    self.raise_coprocessor_unusable(2, pc, in_delay_slot, bus)
                }
            }
            0x33 => self.dispatch_absent_cop_memory(3, pc, in_delay_slot, bus),
            0x38 => self.dispatch_absent_cop_memory(0, pc, in_delay_slot, bus),
            0x39 => self.dispatch_absent_cop_memory(1, pc, in_delay_slot, bus),
            0x3a => {
                if self.cop_memory_usable(2) {
                    self.op_swc2(instr, bus)
                } else {
                    self.raise_coprocessor_unusable(2, pc, in_delay_slot, bus)
                }
            }
            0x3b => self.dispatch_absent_cop_memory(3, pc, in_delay_slot, bus),
            _ => Err(ExecutionError::Unimplemented { opcode, pc, instr }),
        }
    }

    /// COP0 instructions remain available in kernel mode even when SR.CU0 is
    /// clear. COP1/2/3 instructions are gated directly by their CU bit.
    #[inline]
    fn cop_instruction_usable(&self, cop: u8) -> bool {
        let cu = self.cop0[12] & (1 << (28 + cop as u32)) != 0;
        if cop == 0 {
            let user_mode = self.cop0[12] & (1 << 1) != 0;
            !user_mode || cu
        } else {
            cu
        }
    }

    /// The LWCz/SWCz primary opcodes use SR.CUz even for COP0 while the CPU
    /// is in kernel mode. This distinction is covered by the public
    /// `cpu/cop` silicon suite (`MFC0` works with CU0 clear; `SWC0` traps).
    #[inline]
    fn cop_memory_usable(&self, cop: u8) -> bool {
        self.cop0[12] & (1 << (28 + cop as u32)) != 0
    }

    /// The PS1 has no COP1 or COP3. With the corresponding CU bit enabled,
    /// their instruction encodings are accepted as inert operations rather
    /// than Reserved Instruction traps. With CU clear they raise CpU and
    /// report the selected coprocessor in CAUSE.CE.
    fn dispatch_absent_coprocessor(
        &mut self,
        cop: u8,
        pc: u32,
        in_delay_slot: bool,
        bus: &mut Bus,
    ) -> Result<(), ExecutionError> {
        if self.cop_instruction_usable(cop) {
            Ok(())
        } else {
            self.raise_coprocessor_unusable(cop, pc, in_delay_slot, bus)
        }
    }

    /// LWC/SWC for an absent coprocessor has no data-path side effect when
    /// enabled, but still obeys the CU gate. COP0 uses this same behavior for
    /// the otherwise unsupported LWC0/SWC0 encodings.
    fn dispatch_absent_cop_memory(
        &mut self,
        cop: u8,
        pc: u32,
        in_delay_slot: bool,
        bus: &mut Bus,
    ) -> Result<(), ExecutionError> {
        if self.cop_memory_usable(cop) {
            Ok(())
        } else {
            self.raise_coprocessor_unusable(cop, pc, in_delay_slot, bus)
        }
    }

    fn raise_coprocessor_unusable(
        &mut self,
        cop: u8,
        pc: u32,
        in_delay_slot: bool,
        bus: &mut Bus,
    ) -> Result<(), ExecutionError> {
        self.enter_exception(ExceptionCode::CoprocessorUnusable, pc, in_delay_slot);
        self.cop0[13] |= ((cop as u32) & 3) << 28;
        self.stage_hle_unresolved_exception(bus);
        Ok(())
    }

    /// Dispatch table for COP0 instructions (primary opcode `0x10`).
    /// The sub-operation lives in bits 25..=21.
    fn dispatch_cop0(&mut self, instr: u32, bus: &mut Bus) -> Result<(), ExecutionError> {
        let cop_op = ((instr >> 21) & 0x1f) as u8;
        match cop_op {
            0x00 => self.op_mfc0(instr),
            0x04 => self.op_mtc0(instr, bus),
            0x10 => self.op_rfe(),
            // The R3000A accepts the unused COP0 operation fields as inert
            // encodings. `cpu/cop::testCop0InvalidOpcode` observes no trap.
            _ => Ok(()),
        }
    }

    #[inline]
    fn nclip_projection_active(&self) -> bool {
        self.gte_nclip_rtpt_history && self.tick.wrapping_sub(self.gte_nclip_history_tick) <= 4096
    }

    #[inline]
    fn nclip_reads_early_sxy2(&self) -> bool {
        // SCPH-9002, run 74D0: one intervening instruction settles both
        // coordinates after a CPU overwrite of CPU-written SXY2. The probe
        // cleared projection history, so retain the separately measured
        // two-tick window for RTPT history and overwritten transform output.
        match self.tick.wrapping_sub(self.gte_sxy2_write_tick) {
            1 => true,
            2 => self.nclip_projection_active() || self.gte_prev_sxy2_from_transform,
            _ => false,
        }
    }

    /// Dispatch table for COP2 (GTE) instructions (primary opcode
    /// `0x12`). Bit 25 selects: when clear, the upper 5 bits of bits
    /// 25..=21 pick MFC2/CFC2/MTC2/CTC2; when set, the bottom 25 bits
    /// encode a GTE function (RTPS, NCLIP, MVMVA, …).
    fn dispatch_cop2(&mut self, instr: u32, bus: &mut Bus) -> Result<(), ExecutionError> {
        if instr & (1 << 25) != 0 {
            // The GTE is not pipelined: issuing a command while a previous one
            // is still in flight stalls until it completes.
            self.gte_sync(bus);
            // MAC0 has result-read latency: snapshot the now-settled prior
            // MAC0 so a too-soon read returns it (see gte_mac0_* docs).
            self.gte_mac0_stale = self.cop2.read_data(24);
            // FREELOOK (debug): compose the camera delta onto the view
            // transform for RTPS/RTPT only; restored right after the op.
            let fl = self.freelook;
            let freelook_saved = freelook::apply_for_op(&mut self.cop2, &fl, instr);
            // HWB-010 hazard: a transform reading V0 inside the MTC2 VXY0
            // commit window computes its first row with the previous V0.x.
            // MVMVA is console-confirmed; RTPS is included in this env-gated
            // diagnostic path to reproduce the SDK projection schedule.
            let opcode = instr & 0x3f;
            if self.gte_v0x_hazard
                && (opcode == 0x01 || (opcode == 0x12 && (instr >> 15) & 3 == 0))
                && self.tick.wrapping_sub(self.gte_v0xy_write_tick) <= self.gte_v0x_window
            {
                self.cop2.execute_with_stale_v0x(instr, self.gte_prev_v0x);
            } else if (instr & 0x3f) == 0x0c && self.tick.wrapping_sub(self.gte_ir3_write_tick) <= 1
            {
                self.cop2
                    .execute_op_with_stale_ir3(instr, self.gte_prev_ir3 as i16);
            } else {
                self.cop2.execute(instr);
            }
            if let Some(saved) = freelook_saved {
                freelook::restore(&mut self.cop2, &saved);
            }
            // `command_cycles` is the documented internal execution time.
            // The result becomes available on the following CPU cycle: the
            // PAL command-throughput sweep is one cycle per interlock slower
            // than a deadline ending on the final internal cycle.
            self.gte_busy_until = bus.cycles() + Gte::command_cycles(instr) as u64 + 1;
            let recent_cop2_write = self.tick.wrapping_sub(self.gte_last_write_tick) <= 2;
            if (instr & 0x3f) == 0x06 && self.nclip_reads_early_sxy2() {
                // NCLIP's two positive SXY2 products are its early phase.
                // SXY2.x is not forwarded from the immediately preceding
                // MTC2. SXY2.y is forwarded only by the packed (two-cycle)
                // SXY0/SXY1/SXY2 write cadence emitted by the hot path, and
                // only while an RTPT result pipeline remains active.
                let sxy0 = self.cop2.read_data(12);
                let sxy1 = self.cop2.read_data(13);
                let sxy2 = self.cop2.read_data(14);
                let x0 = sxy0 as u16 as i16 as i64;
                let y0 = (sxy0 >> 16) as u16 as i16 as i64;
                let y1 = (sxy1 >> 16) as u16 as i16 as i64;
                let x1 = sxy1 as u16 as i16 as i64;
                let y2 = (sxy2 >> 16) as u16 as i16 as i64;
                let x2 = sxy2 as u16 as i16 as i64;
                let old_x2 = self.gte_prev_sxy2_x as i64;
                let sxy01_gap = self.gte_sxy_write_tick[1].wrapping_sub(self.gte_sxy_write_tick[0]);
                let sxy12_gap = self.gte_sxy_write_tick[2].wrapping_sub(self.gte_sxy_write_tick[1]);
                let history_active = self.nclip_projection_active();
                let spaced_sxy_triplet = history_active && sxy01_gap == 3 && sxy12_gap == 3;
                let early_y2 = if spaced_sxy_triplet
                    || (!history_active && !self.gte_prev_sxy2_from_transform)
                {
                    self.gte_prev_sxy2_y as i64
                } else {
                    y2
                };
                let mac0 = x0 * y1 + x1 * early_y2 + old_x2 * y0 - x0 * y2 - x1 * y0 - x2 * y1;
                self.cop2.write_data(24, mac0 as u32);
                self.gte_mac0_stale = mac0 as u32;
                self.gte_mac0_ready_at = self.tick + MAC0_RESULT_LATENCY;
            } else if recent_cop2_write {
                self.gte_mac0_ready_at = self.tick + MAC0_RESULT_LATENCY;
            } else {
                self.gte_mac0_ready_at = self.tick; // result is immediately readable
            }
            if (24..=27).contains(&self.gte_mac_write_reg)
                && self.tick.wrapping_sub(self.gte_mac_write_tick) <= 1
            {
                self.cop2
                    .write_data(self.gte_mac_write_reg, self.gte_mac_write_value);
                if self.gte_mac_write_reg == 24 {
                    self.gte_mac0_stale = self.gte_mac_write_value;
                }
            }
            match instr & 0x3f {
                // RTPT produces projected coordinates. NCLIP only reads
                // them: it can retain active history but cannot create
                // or revive it. Otherwise CPU-only NCLIP sequences forward
                // the new Y after the first command (v3 4F28, cases 126-139).
                0x30 => {
                    self.gte_nclip_rtpt_history = true;
                    self.gte_nclip_history_tick = self.tick;
                }
                0x06 if self.nclip_projection_active() => self.gte_nclip_history_tick = self.tick,
                _ => self.gte_nclip_rtpt_history = false,
            }
            if matches!(instr & 0x3f, 0x01 | 0x30) {
                self.gte_sxy2_from_transform = true;
            }
            return Ok(());
        }
        let cop_op = ((instr >> 21) & 0x1f) as u8;
        match cop_op {
            // MFC2/CFC2 wait for a running command. hwtest v1.23 records
            // 0x130-0x134 on a launch PAL console: RTPS, a read, then 20 nops
            // costs 37 clocks a turn whichever of SXY2, MAC0, MAC1 or IR1 is
            // read, against 22 when the read comes after RTPS has finished:
            // the read waits exactly as long as another command would.
            // What the read then RETURNS is a separate matter: MAC0 and LZCR
            // can still be stale, by instruction count, as the conformance
            // cases pinned on silicon require (`gte_read_data_latency`).
            0x00 => {
                self.gte_sync(bus);
                self.op_mfc2(instr, bus)
            }
            0x02 => {
                self.gte_sync(bus);
                self.op_cfc2(instr, bus)
            }
            0x04 => self.op_mtc2(instr, bus),
            0x06 => self.op_ctc2(instr, bus),
            // Unassigned COP2 move/control fields are inert on silicon.
            _ => Ok(()),
        }
    }

    /// Load scheduling (LSI's LDSCH): the wait of a RAM load overlaps the
    /// instructions behind it, as long as they need neither the bus nor the
    /// value being loaded. Returns whether `instr` costs nothing for it.
    ///
    /// hwtest v1.23 records 0x125-0x128 with v1.22's 0x74/0xC8/0xCE, 64 turns
    /// of a load followed by k `addiu` on another register, clocks a turn:
    /// 7, 8, 9, 9, 9, 9 (k = 6), 11 (k = 8). The first two instructions behind
    /// a load pay in full; the next four are free; after that the wait is
    /// over.
    fn hides_in_load_shadow(&mut self, instr: u32, bus: &Bus) -> bool {
        let Some(shadow) = self.load_shadow.as_mut() else {
            return false;
        };
        shadow.position += 1;
        let opcode = instr >> 26;
        let touches_bus = opcode >= 0x20;
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        // rt is a destination in the immediate formats, so this errs towards
        // ending the shadow early, never towards hiding a dependent read.
        let reads_loaded = shadow.register != 0 && (rs == shadow.register || rt == shadow.register);
        if touches_bus || reads_loaded || !bus.last_fetch_was_a_cache_hit() || shadow.position > 6 {
            self.load_shadow = None;
            return false;
        }
        shadow.position > 2
    }

    /// Stall the CPU until any in-flight GTE command has completed. Called
    /// before reading a GTE result register (MFC2/CFC2/SWC2) or issuing a new
    /// command, so the modelled frametime charges the GTE latency the CPU
    /// would actually wait on -- and rewards interleaving independent work
    /// between an op and its result read.
    #[inline]
    fn gte_sync(&mut self, bus: &mut Bus) {
        if bus.limit(crate::limits::GTE) {
            return;
        }
        stall_to(bus, self.gte_busy_until);
    }

    /// `MFC2 rt, rd` -- move from COP2 data register `rd` into GPR
    /// `rt`. Like LW, this respects the one-slot load delay so the
    /// next instruction sees the *old* register value.
    fn op_mfc2(&mut self, instr: u32, bus: &Bus) -> Result<(), ExecutionError> {
        let rt = ((instr >> 16) & 0x1f) as u8;
        let rd = ((instr >> 11) & 0x1f) as u8;
        let value = self.gte_read_data_latency(bus, rd);
        if rt != 0 {
            self.pending_load = Some((rt, value));
        }
        Ok(())
    }

    /// Read a GTE data register, applying the MAC0 / LZCR result-read
    /// latency. Every other register reads the live (eagerly computed)
    /// value, matching hardware where MAC1-3 / SXY / SZ settle in time
    /// for a back-to-back read but MAC0 / LZCR do not.
    fn gte_read_data_latency(&self, _bus: &Bus, rd: u8) -> u32 {
        // PSOXIDE_TRACE_STALE=1: log the first stale-serving reads (PC, reg,
        // tick distance) to identify exactly which game code trips the model.
        #[allow(clippy::collapsible_if)]
        if crate::env_flag!("PSOXIDE_TRACE_STALE") {
            use std::sync::atomic::{AtomicU32, Ordering};
            static N: AtomicU32 = AtomicU32::new(0);
            let stale = match rd {
                24 => self.tick < self.gte_mac0_ready_at,
                31 => self.tick < self.gte_lzcr_ready_at,
                _ => false,
            };
            if stale && N.fetch_add(1, Ordering::Relaxed) < 24 {
                let ready = if rd == 24 {
                    self.gte_mac0_ready_at
                } else {
                    self.gte_lzcr_ready_at
                };
                eprintln!(
                    "[stale] pc={:#010x} reg={} tick={} ready_at={} (dist {})",
                    self.pc,
                    rd,
                    self.tick,
                    ready,
                    ready - self.tick
                );
            }
        }
        // Diagnostic bypass: PSOXIDE_NO_GTE_READ_LATENCY=1 returns live
        // values (pre-latency-model behavior) to A/B the model against
        // commercial 3D culling (missing-model investigations).
        if self.gte_read_latency_bypass {
            return self.cop2.read_data(rd);
        }
        match rd {
            24 if self.tick < self.gte_mac0_ready_at => self.gte_mac0_stale,
            31 if self.tick < self.gte_lzcr_ready_at => self.gte_lzcr_stale,
            _ => self.cop2.read_data(rd),
        }
    }

    /// `CFC2 rt, rd` -- same as MFC2 but reads a control register.
    fn op_cfc2(&mut self, instr: u32, _bus: &Bus) -> Result<(), ExecutionError> {
        let rt = ((instr >> 16) & 0x1f) as u8;
        let rd = ((instr >> 11) & 0x1f) as u8;
        let value = self.cop2.read_control(rd);
        if rt != 0 {
            self.pending_load = Some((rt, value));
        }
        Ok(())
    }

    /// `MTC2 rt, rd` -- move from GPR `rt` to COP2 data register `rd`.
    /// Coprocessor writes commit immediately (no delay slot). Writing
    /// LZCS (reg 30) recomputes LZCR (reg 31), which has the same
    /// result-read latency as MAC0: a back-to-back LZCR read returns the
    /// prior count (the off-by-one seen on real hardware).
    fn op_mtc2(&mut self, instr: u32, _bus: &Bus) -> Result<(), ExecutionError> {
        let rt = ((instr >> 16) & 0x1f) as u8;
        let rd = ((instr >> 11) & 0x1f) as u8;
        self.gte_last_write_tick = self.tick;
        if rd == 30 {
            self.gte_lzcr_stale = self.cop2.read_data(31);
            self.gte_lzcr_ready_at = self.tick + LZCR_RESULT_LATENCY;
        }
        if rd == 0 {
            // VXY0 write: remember the V0.x being overwritten and when.
            // An MVMVA issued inside the commit window computes its MAC1
            // phase with this stale value (HWB-010 hazard model).
            self.gte_prev_v0x = self.cop2.read_data(0) as u16 as i16;
            self.gte_v0xy_write_tick = self.tick;
        }
        if (12..=14).contains(&rd) {
            self.gte_sxy_write_tick[(rd - 12) as usize] = self.tick;
        }
        if rd == 14 {
            let previous = self.cop2.read_data(14);
            self.gte_prev_sxy2_x = previous as u16 as i16;
            self.gte_prev_sxy2_y = (previous >> 16) as u16 as i16;
            self.gte_prev_sxy2_from_transform = self.gte_sxy2_from_transform;
            self.gte_sxy2_from_transform = false;
            self.gte_sxy2_write_tick = self.tick;
        }
        if rd == 11 {
            // The forwarding latch retains the previous CPU-supplied IR3,
            // not an intervening command's architectural IR3 result. In the
            // burned sequence SQR changes visible IR3 to 466, but OP's first
            // row still consumes the earlier MTC2 value 0x0567.
            self.gte_prev_ir3 = self.gte_last_mtc2_ir3;
            self.gte_last_mtc2_ir3 = self.gpr(rt);
            self.gte_ir3_write_tick = self.tick;
        }
        if (24..=27).contains(&rd) {
            self.gte_mac_write_tick = self.tick;
            self.gte_mac_write_reg = rd;
            self.gte_mac_write_value = self.gpr(rt);
        }
        self.cop2.write_data(rd, self.gpr(rt));
        Ok(())
    }

    /// `CTC2 rt, rd` -- same as MTC2 but writes a control register.
    /// Writes commit immediately: the staged-settle and drop-during-exec
    /// CTC2 hazard models that once lived here were refuted on silicon:
    /// every RT settle/drop sweep case passed.
    fn op_ctc2(&mut self, instr: u32, _bus: &Bus) -> Result<(), ExecutionError> {
        let rt = ((instr >> 16) & 0x1f) as u8;
        let rd = ((instr >> 11) & 0x1f) as u8;
        self.gte_last_write_tick = self.tick;
        self.cop2.write_control(rd, self.gpr(rt));
        Ok(())
    }

    /// `LWC2 rt, offset(rs)` -- load 32-bit word from memory into COP2
    /// data register `rt`. No GPR is touched, so no load-delay slot.
    fn op_lwc2(&mut self, instr: u32, bus: &mut Bus) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let offset = (instr as i16) as i32 as u32;
        let addr = self.gpr(rs).wrapping_add(offset);
        self.charge_read(bus, addr, AccessWidth::Word);
        let value = self.read_word(addr, bus);
        self.cop2.write_data(rt, value);
        Ok(())
    }

    /// `SWC2 rt, offset(rs)` -- store COP2 data register `rt` to memory.
    fn op_swc2(&mut self, instr: u32, bus: &mut Bus) -> Result<(), ExecutionError> {
        if self.cache_isolated() {
            return Ok(());
        }
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let offset = (instr as i16) as i32 as u32;
        let addr = self.gpr(rs).wrapping_add(offset);
        #[cfg(feature = "strict-exp2")]
        if self.store_bus_error(addr, bus) {
            return Ok(());
        }
        // SWC2 stores a GTE register, so it reads a result exactly as MFC2
        // does: it waits for a running command (psx-spx lists MFC2, CFC2 and
        // SWC2 as the reads that interlock; hwtest records 0x130-0x134 pin
        // the MFC2 wait on silicon), and MAC0/LZCR can still come back stale
        // by instruction count.
        self.gte_sync(bus);
        let value = self.gte_read_data_latency(bus, rt);
        bus.cpu_write32(addr, value);
        Ok(())
    }

    fn dispatch_regimm(&mut self, instr: u32, pc: u32) -> Result<(), ExecutionError> {
        let rt = ((instr >> 16) & 0x1f) as u8;
        match rt {
            0x00 => self.op_bltz(instr, pc),
            0x01 => self.op_bgez(instr, pc),
            0x10 => self.op_bltzal(instr, pc),
            0x11 => self.op_bgezal(instr, pc),
            _ => Err(ExecutionError::Unimplemented {
                opcode: 0x01,
                pc,
                instr,
            }),
        }
    }

    /// `MTC0 rt, rd` -- move from CPU GPR `rt` to COP0 register `rd`.
    fn op_mtc0(&mut self, instr: u32, bus: &mut Bus) -> Result<(), ExecutionError> {
        // Opt-in trace: catch anything setting SR.BEV (bit 22) mid-run --
        // exceptions then vector through the ROM handler and fall off the
        // mapped BIOS, which presents as a wild pc at 0xbfc80000.
        if crate::env_flag!("PSOXIDE_TRACE_EXC") {
            let rd = (instr >> 11) & 31;
            let rt = ((instr >> 16) & 31) as u8;
            let v = self.gpr(rt);
            if rd == 12 && v & (1 << 22) != 0 {
                eprintln!(
                    "[cpu] MTC0 SR with BEV set: value=0x{v:08x} pc=0x{:08x}",
                    self.pc()
                );
            }
        }

        let rt = ((instr >> 16) & 0x1f) as u8;
        let rd = ((instr >> 11) & 0x1f) as usize;
        let value = self.gpr(rt);
        if rd == 12 {
            self.cc_dma_event(
                bus,
                CcDmaEvent::Status {
                    old: self.cop0[12],
                    new: value,
                },
            );
        }
        self.cop0[rd] = value;
        Ok(())
    }

    /// Dispatch table for primary-opcode `SPECIAL` (0x00), selected by
    /// the 6-bit function field in bits 5..=0.
    fn dispatch_special(
        &mut self,
        instr: u32,
        pc: u32,
        in_delay_slot: bool,
        bus: &mut Bus,
    ) -> Result<(), ExecutionError> {
        let funct = (instr & 0x3f) as u8;
        match funct {
            0x00 => self.op_sll(instr),
            0x02 => self.op_srl(instr),
            0x03 => self.op_sra(instr),
            0x04 => self.op_sllv(instr),
            0x06 => self.op_srlv(instr),
            0x07 => self.op_srav(instr),
            0x08 => self.op_jr(instr, pc),
            0x09 => self.op_jalr(instr, pc),
            0x0c => self.op_syscall(pc, in_delay_slot),
            0x0d => {
                let code = (instr >> 6) & 0x000f_ffff;
                if code == crate::pcdrv::POLLHOST_CODE && bus.pcdrv_enabled() {
                    // `pollhost()`: the dev kit's debug monitor looked for
                    // host commands and resumed. Nothing is attached here.
                    return Ok(());
                }
                let args = [self.gprs[5], self.gprs[6], self.gprs[7]];
                if let Some((v0, v1)) = bus.pcdrv_call(code, args) {
                    self.gprs[2] = v0;
                    self.gprs[3] = v1;
                    return Ok(());
                }
                self.op_break(pc, in_delay_slot)
            }
            // MFHI/MFLO read the multiply/divide unit; stall until an
            // in-flight MULT/DIV has retired (the R3000A HI/LO interlock).
            0x10 => {
                if !bus.limit(crate::limits::MULDIV) {
                    hilo_stall_to(bus, self.hilo_busy_until);
                }
                self.op_mfhi(instr)
            }
            // MTHI/MTLO write the unit's registers outright: a multiply or
            // divide still running is cancelled with its interlock (hwtest
            // v2.1: `multu; mtlo; mflo` costs the same as three plain
            // instructions on a console, however large the multiplier).
            0x11 => {
                self.hilo_busy_until = 0;
                self.op_mthi(instr)
            }
            0x12 => {
                if !bus.limit(crate::limits::MULDIV) {
                    hilo_stall_to(bus, self.hilo_busy_until);
                }
                self.op_mflo(instr)
            }
            0x13 => {
                self.hilo_busy_until = 0;
                self.op_mtlo(instr)
            }
            // MULT/MULTU/DIV/DIVU run asynchronously: charge their latency so
            // a dependent MFHI/MFLO stalls and interleaved work hides it.
            0x18 => {
                let cycles = mult_cycles(self.gpr(((instr >> 21) & 0x1f) as u8), true);
                let r = self.op_mult(instr);
                self.hilo_busy_until = bus.cycles() + cycles as u64 + 1;
                r
            }
            0x19 => {
                let cycles = mult_cycles(self.gpr(((instr >> 21) & 0x1f) as u8), false);
                let r = self.op_multu(instr);
                self.hilo_busy_until = bus.cycles() + cycles as u64 + 1;
                r
            }
            0x1a => {
                let r = self.op_div(instr);
                self.hilo_busy_until = bus.cycles() + DIV_CYCLES as u64 + 1;
                r
            }
            0x1b => {
                let r = self.op_divu(instr);
                self.hilo_busy_until = bus.cycles() + DIV_CYCLES as u64 + 1;
                r
            }
            0x20 => self.op_add(instr),
            0x21 => self.op_addu(instr),
            0x22 => self.op_sub(instr),
            0x23 => self.op_subu(instr),
            0x24 => self.op_and(instr),
            0x25 => self.op_or(instr),
            0x26 => self.op_xor(instr),
            0x27 => self.op_nor(instr),
            0x2a => self.op_slt(instr),
            0x2b => self.op_sltu(instr),
            _ => Err(ExecutionError::UnimplementedSpecial { funct, pc, instr }),
        }
    }

    /// `LUI rt, imm16` -- load upper immediate: `rt = imm16 << 16`.
    fn op_lui(&mut self, instr: u32) -> Result<(), ExecutionError> {
        let rt = ((instr >> 16) & 0x1f) as u8;
        let imm = instr & 0xffff;
        self.set_gpr(rt, imm << 16);
        Ok(())
    }

    /// `ADDI rt, rs, imm16` -- add sign-extended immediate, signed.
    ///
    /// Differs from `ADDIU` in one place: on signed overflow, the
    /// destination register is left unchanged and a 12 (Overflow)
    /// exception fires. Games occasionally rely on the trap for
    /// range-check idioms -- treating `ADDI` as `ADDIU` means those
    /// games silently run past what should have been a clamped value.
    fn op_addi(&mut self, instr: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let imm = (instr as i16) as i32;
        let a = self.gpr(rs) as i32;
        match a.checked_add(imm) {
            Some(sum) => {
                self.set_gpr(rt, sum as u32);
                Ok(())
            }
            None => {
                // Signed overflow -- destination unchanged, raise
                // CAUSE.ExcCode = 12 (Overflow).
                let in_delay_slot = self.executing_in_branch_delay;
                self.enter_exception(ExceptionCode::Overflow, self.pc, in_delay_slot);
                Ok(())
            }
        }
    }

    /// `ADDIU rt, rs, imm16` -- add sign-extended immediate, no overflow trap:
    /// `rt = rs + sign_extend(imm16)`.
    ///
    /// Despite the "U" in the name, both operands are interpreted with
    /// the same bit pattern; the difference from `ADDI` is only that
    /// arithmetic overflow does not raise an exception.
    fn op_addiu(&mut self, instr: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let imm = (instr as i16) as i32 as u32;
        self.set_gpr(rt, self.gpr(rs).wrapping_add(imm));
        Ok(())
    }

    /// `ORI rt, rs, imm16` -- bitwise OR with zero-extended immediate:
    /// `rt = rs | imm16`.
    fn op_ori(&mut self, instr: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let imm = instr & 0xffff;
        self.set_gpr(rt, self.gpr(rs) | imm);
        Ok(())
    }

    /// `OR rd, rs, rt` -- bitwise OR of two registers: `rd = rs | rt`.
    fn op_or(&mut self, instr: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let rd = ((instr >> 11) & 0x1f) as u8;
        self.set_gpr(rd, self.gpr(rs) | self.gpr(rt));
        Ok(())
    }

    /// `ADDU rd, rs, rt` -- add unsigned (no overflow trap): `rd = rs + rt`.
    fn op_addu(&mut self, instr: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let rd = ((instr >> 11) & 0x1f) as u8;
        self.set_gpr(rd, self.gpr(rs).wrapping_add(self.gpr(rt)));
        Ok(())
    }

    /// `SLT rd, rs, rt` -- set-less-than, signed: `rd = (rs < rt) ? 1 : 0`.
    fn op_slt(&mut self, instr: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let rd = ((instr >> 11) & 0x1f) as u8;
        let lhs = self.gpr(rs) as i32;
        let rhs = self.gpr(rt) as i32;
        self.set_gpr(rd, (lhs < rhs) as u32);
        Ok(())
    }

    /// `SLTU rd, rs, rt` -- set-less-than, unsigned.
    fn op_sltu(&mut self, instr: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let rd = ((instr >> 11) & 0x1f) as u8;
        self.set_gpr(rd, (self.gpr(rs) < self.gpr(rt)) as u32);
        Ok(())
    }

    /// `SLL rd, rt, sa` -- shift left logical by `sa` bits.
    /// When `rd = rt = sa = 0`, the whole encoding is `0x0000_0000`,
    /// which is the canonical `NOP`.
    fn op_sll(&mut self, instr: u32) -> Result<(), ExecutionError> {
        let rt = ((instr >> 16) & 0x1f) as u8;
        let rd = ((instr >> 11) & 0x1f) as u8;
        let sa = (instr >> 6) & 0x1f;
        self.set_gpr(rd, self.gpr(rt) << sa);
        Ok(())
    }

    /// `J target` -- unconditional jump. The 26-bit `target` is left-shifted
    /// by 2 and merged with the top 4 bits of the delay-slot's PC
    /// (`pc + 4`) to form the absolute destination.
    ///
    /// The delay slot (the instruction immediately after the jump)
    /// executes before PC actually lands at the target -- this happens
    /// via [`Cpu::step`]'s `pending_pc` handling.
    fn op_j(&mut self, instr: u32, pc: u32) -> Result<(), ExecutionError> {
        let target_field = instr & 0x03ff_ffff;
        let delay_slot_pc = pc.wrapping_add(4);
        let target = (delay_slot_pc & 0xf000_0000) | (target_field << 2);
        self.pending_pc = Some(target);
        Ok(())
    }

    /// `BEQ rs, rt, offset` -- branch (delay-slotted) if `rs == rt`.
    /// Target = `(pc + 4) + (sign_extend(offset) << 2)`.
    fn op_beq(&mut self, instr: u32, pc: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        if self.gpr(rs) == self.gpr(rt) {
            self.pending_pc = Some(branch_target(pc, instr));
        }
        Ok(())
    }

    /// `BNE rs, rt, offset` -- branch (delay-slotted) if `rs != rt`.
    fn op_bne(&mut self, instr: u32, pc: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        if self.gpr(rs) != self.gpr(rt) {
            self.pending_pc = Some(branch_target(pc, instr));
        }
        Ok(())
    }

    /// `LW rt, offset(rs)` -- load word: `rt = mem[rs + sign_ext(offset)]`.
    ///
    /// The R3000A has a one-slot load delay: the loaded value lands in
    /// `rt` at the end of the *next* instruction, not this one. We
    /// stage the load in `pending_load`; [`Cpu::step`] commits it
    /// after the following instruction executes.
    fn op_lw(&mut self, instr: u32, bus: &mut Bus) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let offset = (instr as i16) as i32 as u32;
        let addr = self.gpr(rs).wrapping_add(offset);
        // Alignment traps happen before the memory transaction.
        if addr & 3 != 0 {
            self.raise_address_error(ExceptionCode::AddressErrorLoad, addr, bus);
            return Ok(());
        }
        self.charge_read(bus, addr, AccessWidth::Word);
        let value = self.read_word(addr, bus);
        // Loads to $zero are no-ops; never queue a commit to it.
        if rt != 0 {
            self.pending_load = Some((rt, value));
        }
        Ok(())
    }

    /// `SW rt, offset(rs)` -- store word: `mem[rs + sign_ext(offset)] = rt`.
    ///
    /// If COP0 Status Register bit 16 (IsC -- isolate cache) is set, the
    /// store is redirected to instruction-cache tag or code RAM according
    /// to BCC.TAG. The BIOS uses word stores in this mode to invalidate all
    /// tags and then clear the cache's code RAM without touching main RAM.
    fn op_sw(&mut self, instr: u32, bus: &mut Bus) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let offset = (instr as i16) as i32 as u32;
        let addr = self.gpr(rs).wrapping_add(offset);
        // Alignment trap before the store reaches memory.
        if addr & 3 != 0 {
            self.raise_address_error(ExceptionCode::AddressErrorStore, addr, bus);
            return Ok(());
        }
        #[cfg(feature = "strict-exp2")]
        if self.store_bus_error(addr, bus) {
            return Ok(());
        }
        self.write_word(addr, self.gpr(rt), bus);
        Ok(())
    }

    fn op_mfc0(&mut self, instr: u32) -> Result<(), ExecutionError> {
        let rt = ((instr >> 16) & 0x1f) as u8;
        let rd = ((instr >> 11) & 0x1f) as usize;
        if rt != 0 {
            self.pending_load = Some((rt, self.cop0[rd]));
        }
        Ok(())
    }

    fn op_rfe(&mut self) -> Result<(), ExecutionError> {
        // Restore the previous KU/IE pair by shifting SR[5:0] right by two.
        //
        // Exception-depth bookkeeping: decrement the handler-depth
        // counter. When it reaches zero we've exited the outermost
        // handler and can clear the `clean_irq_entry` latch -- the
        // parity harness's aggregation then stops silently
        // absorbing steps and starts recording user-code
        // instructions again.
        let sr = self.cop0[12];
        let restored = (sr & !0b1111) | ((sr >> 2) & 0b1111);
        self.cop0[12] = restored;
        self.isr_depth = self.isr_depth.saturating_sub(1);
        if self.isr_depth == 0 {
            self.clean_irq_entry = false;
        }
        Ok(())
    }

    fn op_jal(&mut self, instr: u32, pc: u32) -> Result<(), ExecutionError> {
        let target_field = instr & 0x03ff_ffff;
        let delay_slot_pc = pc.wrapping_add(4);
        let target = (delay_slot_pc & 0xf000_0000) | (target_field << 2);
        self.set_gpr(31, delay_slot_pc.wrapping_add(4));
        self.pending_pc = Some(target);
        Ok(())
    }

    fn op_jr(&mut self, instr: u32, _pc: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        self.pending_pc = Some(self.gpr(rs));
        Ok(())
    }

    fn op_jalr(&mut self, instr: u32, pc: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rd = ((instr >> 11) & 0x1f) as u8;
        let target = self.gpr(rs);
        self.set_gpr(rd, pc.wrapping_add(8));
        self.pending_pc = Some(target);
        Ok(())
    }

    fn op_blez(&mut self, instr: u32, pc: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        if (self.gpr(rs) as i32) <= 0 {
            self.pending_pc = Some(branch_target(pc, instr));
        }
        Ok(())
    }

    fn op_bgtz(&mut self, instr: u32, pc: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        if (self.gpr(rs) as i32) > 0 {
            self.pending_pc = Some(branch_target(pc, instr));
        }
        Ok(())
    }

    fn op_bltz(&mut self, instr: u32, pc: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        if (self.gpr(rs) as i32) < 0 {
            self.pending_pc = Some(branch_target(pc, instr));
        }
        Ok(())
    }

    fn op_bgez(&mut self, instr: u32, pc: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        if (self.gpr(rs) as i32) >= 0 {
            self.pending_pc = Some(branch_target(pc, instr));
        }
        Ok(())
    }

    fn op_bltzal(&mut self, instr: u32, pc: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        self.set_gpr(31, pc.wrapping_add(8));
        if (self.gpr(rs) as i32) < 0 {
            self.pending_pc = Some(branch_target(pc, instr));
        }
        Ok(())
    }

    fn op_bgezal(&mut self, instr: u32, pc: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        self.set_gpr(31, pc.wrapping_add(8));
        if (self.gpr(rs) as i32) >= 0 {
            self.pending_pc = Some(branch_target(pc, instr));
        }
        Ok(())
    }

    fn op_slti(&mut self, instr: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let imm = (instr as i16) as i32;
        self.set_gpr(rt, ((self.gpr(rs) as i32) < imm) as u32);
        Ok(())
    }

    fn op_sltiu(&mut self, instr: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let imm = (instr as i16) as i32 as u32;
        self.set_gpr(rt, (self.gpr(rs) < imm) as u32);
        Ok(())
    }

    fn op_andi(&mut self, instr: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let imm = instr & 0xffff;
        self.set_gpr(rt, self.gpr(rs) & imm);
        Ok(())
    }

    fn op_xori(&mut self, instr: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let imm = instr & 0xffff;
        self.set_gpr(rt, self.gpr(rs) ^ imm);
        Ok(())
    }

    fn op_lb(&mut self, instr: u32, bus: &mut Bus) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let offset = (instr as i16) as i32 as u32;
        let addr = self.gpr(rs).wrapping_add(offset);
        self.charge_read(bus, addr, AccessWidth::Byte);
        let value = self.read_byte(addr, bus) as i8 as i32 as u32;
        if rt != 0 {
            self.pending_load = Some((rt, value));
        }
        Ok(())
    }

    fn op_lbu(&mut self, instr: u32, bus: &mut Bus) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let offset = (instr as i16) as i32 as u32;
        let addr = self.gpr(rs).wrapping_add(offset);
        self.charge_read(bus, addr, AccessWidth::Byte);
        let value = self.read_byte(addr, bus) as u32;
        if rt != 0 {
            self.pending_load = Some((rt, value));
        }
        Ok(())
    }

    fn op_lh(&mut self, instr: u32, bus: &mut Bus) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let offset = (instr as i16) as i32 as u32;
        let addr = self.gpr(rs).wrapping_add(offset);
        if addr & 1 != 0 {
            self.raise_address_error(ExceptionCode::AddressErrorLoad, addr, bus);
            return Ok(());
        }
        self.charge_read(bus, addr, AccessWidth::Half);
        let value = self.read_half(addr, bus) as i16 as i32 as u32;
        if rt != 0 {
            self.pending_load = Some((rt, value));
        }
        Ok(())
    }

    fn op_lhu(&mut self, instr: u32, bus: &mut Bus) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let offset = (instr as i16) as i32 as u32;
        let addr = self.gpr(rs).wrapping_add(offset);
        if addr & 1 != 0 {
            self.raise_address_error(ExceptionCode::AddressErrorLoad, addr, bus);
            return Ok(());
        }
        self.charge_read(bus, addr, AccessWidth::Half);
        let value = self.read_half(addr, bus) as u32;
        if rt != 0 {
            self.pending_load = Some((rt, value));
        }
        Ok(())
    }

    fn op_sb(&mut self, instr: u32, bus: &mut Bus) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let offset = (instr as i16) as i32 as u32;
        let addr = self.gpr(rs).wrapping_add(offset);
        #[cfg(feature = "strict-exp2")]
        if self.store_bus_error(addr, bus) {
            return Ok(());
        }
        self.write_byte(addr, self.gpr(rt), bus);
        Ok(())
    }

    fn op_sh(&mut self, instr: u32, bus: &mut Bus) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let offset = (instr as i16) as i32 as u32;
        let addr = self.gpr(rs).wrapping_add(offset);
        if addr & 1 != 0 {
            self.raise_address_error(ExceptionCode::AddressErrorStore, addr, bus);
            return Ok(());
        }
        #[cfg(feature = "strict-exp2")]
        if self.store_bus_error(addr, bus) {
            return Ok(());
        }
        self.write_half(addr, self.gpr(rt), bus);
        Ok(())
    }

    /// `LWL rt, offset(rs)` -- Load Word Left. Together with `LWR`,
    /// loads a 32-bit word that may be unaligned. LWL reads the word
    /// containing `addr` and merges its high-order bytes into `rt`
    /// from the top down.
    ///
    /// Unaligned memcpy sequence: `LWL rt, 3(rs)` + `LWR rt, 0(rs)`
    /// loads 4 bytes from `rs..rs+4` regardless of alignment.
    ///
    /// Also: LWL/LWR preserve bytes in the destination they don't
    /// overwrite, so the delay-slot value of `rt` matters -- the
    /// previous instruction's committing load gets **merged**, not
    /// squashed (the opposite of non-load writes). The staged `rt` is read
    /// from the pending-load slot.
    fn op_lwl(&mut self, instr: u32, bus: &mut Bus) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let offset = (instr as i16) as i32 as u32;
        let addr = self.gpr(rs).wrapping_add(offset);
        let word = self.read_lwl_lanes(addr, bus);
        // If there's a pending-commit load for the same register, see
        // its staged value instead of the current register file --
        // that's what matches hardware's LWL-LWR-merge convention.
        let current = self.staged_gpr(rt);
        // LWL lane table (MIPS architecture, PSX-SPX):
        //   (addr & 3): 0 → shift=24 mask=0x00FFFFFF
        //               1 → shift=16 mask=0x0000FFFF
        //               2 → shift=8  mask=0x000000FF
        //               3 → shift=0  mask=0x00000000
        // Visually for Mem=1234, Reg=abcd:
        //   addr=0 → 4bcd   (low byte of mem goes to rt's MSB)
        //   addr=1 → 34cd
        //   addr=2 → 234d
        //   addr=3 → 1234   (full 4-byte load)
        let shift = (3 - (addr & 3)) * 8;
        let mask = !(0xffff_ffffu32 << shift);
        let merged = (current & mask) | (word << shift);
        if rt != 0 {
            self.pending_load = Some((rt, merged));
        }
        Ok(())
    }

    /// `LWR rt, offset(rs)` -- Load Word Right. Mirror of LWL; merges
    /// the low-order bytes of the word containing `addr` into `rt`.
    fn op_lwr(&mut self, instr: u32, bus: &mut Bus) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let offset = (instr as i16) as i32 as u32;
        let addr = self.gpr(rs).wrapping_add(offset);
        // LWL/LWR targeting the same register are architecturally
        // interlocked: LWR sees the staged LWL result and the pair pays one
        // merge cycle. This is why the public SPU unaligned-word probe lands
        // at ~39 cycles rather than two independent full-word transactions.
        if self
            .committing_load
            .is_some_and(|(pending_reg, _)| pending_reg == rt)
        {
            bus.add_cycles(Self::unaligned_lane_cycles(addr, 1));
        }
        let word = self.read_lwr_lanes(addr, bus);
        let current = self.staged_gpr(rt);
        let shift = (addr & 3) * 8;
        let mask = 0xffff_ffffu32 >> (24 - shift);
        let merged = (current & !(0xffff_ffffu32 >> shift)) | (word >> shift);
        let _ = mask; // the mask form above is equivalent to the >> chain used
        if rt != 0 {
            self.pending_load = Some((rt, merged));
        }
        Ok(())
    }

    /// `SWL rt, offset(rs)` -- Store Word Left. Mirror of LWL on the
    /// store side. Writes `rt`'s high bytes into the word containing
    /// `addr`, preserving the lower bytes of the memory word.
    fn op_swl(&mut self, instr: u32, bus: &mut Bus) -> Result<(), ExecutionError> {
        if self.cache_isolated() {
            return Ok(());
        }
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let offset = (instr as i16) as i32 as u32;
        let addr = self.gpr(rs).wrapping_add(offset);
        let aligned = addr & !3;
        #[cfg(feature = "strict-exp2")]
        if self.store_bus_error(aligned, bus) {
            return Ok(());
        }
        self.charge_unaligned_store_read(bus, aligned);
        let mem = bus.read32(aligned);
        let reg = self.gpr(rt);
        let shift = (addr & 3) * 8;
        let merged = (mem & !(0xffff_ffffu32 >> (24 - shift))) | (reg >> (24 - shift));
        // Charged as the ordinary store it is on the bus.
        bus.cpu_write32(aligned, merged);
        Ok(())
    }

    /// `SWR rt, offset(rs)` -- Store Word Right. Mirror of LWR on the
    /// store side.
    fn op_swr(&mut self, instr: u32, bus: &mut Bus) -> Result<(), ExecutionError> {
        if self.cache_isolated() {
            return Ok(());
        }
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let offset = (instr as i16) as i32 as u32;
        let addr = self.gpr(rs).wrapping_add(offset);
        let aligned = addr & !3;
        #[cfg(feature = "strict-exp2")]
        if self.store_bus_error(aligned, bus) {
            return Ok(());
        }
        self.charge_unaligned_store_read(bus, aligned);
        let mem = bus.read32(aligned);
        let reg = self.gpr(rt);
        let shift = (addr & 3) * 8;
        let merged = (mem & !(0xffff_ffffu32 << shift)) | (reg << shift);
        // Charged as the ordinary store it is on the bus.
        bus.cpu_write32(aligned, merged);
        Ok(())
    }

    /// Return the register value that would be seen by an LWL/LWR
    /// merge: prefer the staged (`committing_load`) value if one is
    /// pending for this register, else the current register file.
    /// Matches R3000 hardware behaviour where LWL and LWR merge with
    /// a load delay they share with each other.
    fn staged_gpr(&self, index: u8) -> u32 {
        if let Some((reg, value)) = &self.committing_load {
            if *reg == index {
                return *value;
            }
        }
        self.gpr(index)
    }

    fn op_srl(&mut self, instr: u32) -> Result<(), ExecutionError> {
        let rt = ((instr >> 16) & 0x1f) as u8;
        let rd = ((instr >> 11) & 0x1f) as u8;
        let sa = (instr >> 6) & 0x1f;
        self.set_gpr(rd, self.gpr(rt) >> sa);
        Ok(())
    }

    fn op_sra(&mut self, instr: u32) -> Result<(), ExecutionError> {
        let rt = ((instr >> 16) & 0x1f) as u8;
        let rd = ((instr >> 11) & 0x1f) as u8;
        let sa = (instr >> 6) & 0x1f;
        self.set_gpr(rd, ((self.gpr(rt) as i32) >> sa) as u32);
        Ok(())
    }

    fn op_sllv(&mut self, instr: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let rd = ((instr >> 11) & 0x1f) as u8;
        self.set_gpr(rd, self.gpr(rt) << (self.gpr(rs) & 0x1f));
        Ok(())
    }

    fn op_srlv(&mut self, instr: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let rd = ((instr >> 11) & 0x1f) as u8;
        self.set_gpr(rd, self.gpr(rt) >> (self.gpr(rs) & 0x1f));
        Ok(())
    }

    fn op_srav(&mut self, instr: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let rd = ((instr >> 11) & 0x1f) as u8;
        self.set_gpr(rd, ((self.gpr(rt) as i32) >> (self.gpr(rs) & 0x1f)) as u32);
        Ok(())
    }

    /// `ADD rd, rs, rt` -- signed add. Raises Overflow (code 12) on
    /// signed overflow; destination unchanged. `ADDU` is the wrap-
    /// silently variant.
    fn op_add(&mut self, instr: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let rd = ((instr >> 11) & 0x1f) as u8;
        let a = self.gpr(rs) as i32;
        let b = self.gpr(rt) as i32;
        match a.checked_add(b) {
            Some(sum) => {
                self.set_gpr(rd, sum as u32);
                Ok(())
            }
            None => {
                let in_delay_slot = self.executing_in_branch_delay;
                self.enter_exception(ExceptionCode::Overflow, self.pc, in_delay_slot);
                Ok(())
            }
        }
    }

    /// `SUB rd, rs, rt` -- signed subtract. Raises Overflow (code 12)
    /// on signed overflow; destination unchanged. `SUBU` wraps.
    fn op_sub(&mut self, instr: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let rd = ((instr >> 11) & 0x1f) as u8;
        let a = self.gpr(rs) as i32;
        let b = self.gpr(rt) as i32;
        match a.checked_sub(b) {
            Some(diff) => {
                self.set_gpr(rd, diff as u32);
                Ok(())
            }
            None => {
                let in_delay_slot = self.executing_in_branch_delay;
                self.enter_exception(ExceptionCode::Overflow, self.pc, in_delay_slot);
                Ok(())
            }
        }
    }

    fn op_subu(&mut self, instr: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let rd = ((instr >> 11) & 0x1f) as u8;
        self.set_gpr(rd, self.gpr(rs).wrapping_sub(self.gpr(rt)));
        Ok(())
    }

    fn op_and(&mut self, instr: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let rd = ((instr >> 11) & 0x1f) as u8;
        self.set_gpr(rd, self.gpr(rs) & self.gpr(rt));
        Ok(())
    }

    fn op_xor(&mut self, instr: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let rd = ((instr >> 11) & 0x1f) as u8;
        self.set_gpr(rd, self.gpr(rs) ^ self.gpr(rt));
        Ok(())
    }

    fn op_nor(&mut self, instr: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let rd = ((instr >> 11) & 0x1f) as u8;
        self.set_gpr(rd, !(self.gpr(rs) | self.gpr(rt)));
        Ok(())
    }

    fn op_mfhi(&mut self, instr: u32) -> Result<(), ExecutionError> {
        let rd = ((instr >> 11) & 0x1f) as u8;
        let hi = self.hi;
        self.set_gpr(rd, hi);
        Ok(())
    }

    fn op_mthi(&mut self, instr: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        self.hi = self.gpr(rs);
        Ok(())
    }

    fn op_mflo(&mut self, instr: u32) -> Result<(), ExecutionError> {
        let rd = ((instr >> 11) & 0x1f) as u8;
        let lo = self.lo;
        self.set_gpr(rd, lo);
        Ok(())
    }

    fn op_mtlo(&mut self, instr: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        self.lo = self.gpr(rs);
        Ok(())
    }

    fn op_mult(&mut self, instr: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let result = (self.gpr(rs) as i32 as i64) * (self.gpr(rt) as i32 as i64);
        self.hi = (result >> 32) as u32;
        self.lo = result as u32;
        Ok(())
    }

    fn op_multu(&mut self, instr: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let result = (self.gpr(rs) as u64) * (self.gpr(rt) as u64);
        self.hi = (result >> 32) as u32;
        self.lo = result as u32;
        Ok(())
    }

    fn op_div(&mut self, instr: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let n = self.gpr(rs) as i32;
        let d = self.gpr(rt) as i32;
        if d == 0 {
            self.hi = n as u32;
            self.lo = if n < 0 { 1 } else { u32::MAX };
        } else if n == i32::MIN && d == -1 {
            self.hi = 0;
            self.lo = i32::MIN as u32;
        } else {
            self.hi = (n % d) as u32;
            self.lo = (n / d) as u32;
        }
        Ok(())
    }

    fn op_divu(&mut self, instr: u32) -> Result<(), ExecutionError> {
        let rs = ((instr >> 21) & 0x1f) as u8;
        let rt = ((instr >> 16) & 0x1f) as u8;
        let n = self.gpr(rs);
        let d = self.gpr(rt);
        if d == 0 {
            self.hi = n;
            self.lo = u32::MAX;
        } else {
            self.hi = n % d;
            self.lo = n / d;
        }
        Ok(())
    }

    /// COP0 SR bit 16 (IsC). When set, D-cache is isolated from memory
    /// and loads/stores don't reach RAM.
    #[inline]
    fn cache_isolated(&self) -> bool {
        self.cop0[12] & (1 << 16) != 0
    }

    /// Interrupts against GTE commands, as a console behaves (hwtest v1.24
    /// cases 0xC8-0xCB, psx-spx "Interrupts vs GTE Commands"): an interrupt
    /// raised during the instruction before a GTE command is taken after
    /// the command has executed, with EPC pointing at the command. A handler
    /// that returns to EPC therefore runs it twice; the BIOS handler and
    /// psx-rt step EPC over it.
    ///
    /// Interrupts are otherwise dispatched at branch boundaries
    /// (gate-pinned), so this samples the line at the two boundaries around
    /// the instruction before each GTE command: armed at the start of that
    /// instruction when nothing is pending, and returning `true` (take the
    /// interrupt after this step) when the command starts with one pending.
    /// An interrupt already pending before would have been taken earlier on
    /// silicon and keeps the deferral in [`Cpu::should_take_interrupt`].
    /// A delay-slot command is excluded: EPC would hold the branch.
    #[inline(always)]
    fn gte_irq_hazard(&mut self, pc: u32, bus: &mut Bus) -> bool {
        const IRQ_ENABLED: u32 = 0x401;
        let watched = self.gte_irq_watch.take() == Some(pc);
        if self.cop0[12] & IRQ_ENABLED != IRQ_ENABLED {
            return false;
        }
        let next = self.pending_pc.unwrap_or(pc.wrapping_add(4));
        let next_is_gte = bus
            .peek_instruction(next)
            .is_some_and(|word| word & 0xfe00_0000 == 0x4a00_0000);
        if !watched && !next_is_gte {
            return false;
        }
        self.gte_irq_sample(watched, next_is_gte.then_some(next), bus)
    }

    /// The slow half of [`Cpu::gte_irq_hazard`], reached only around GTE
    /// commands.
    #[inline(never)]
    fn gte_irq_sample(&mut self, watched: bool, next_gte: Option<u32>, bus: &mut Bus) -> bool {
        bus.drain_scheduler_events_post_op();
        let pending = bus.external_interrupt_pending();
        if watched && self.pending_pc.is_none() && !self.branch_delay_next && pending {
            return true;
        }
        if !pending {
            self.gte_irq_watch = next_gte;
        }
        false
    }

    /// `true` when the CPU should take an interrupt exception right
    /// now:
    ///   `(I_STAT & I_MASK) && ((SR & 0x401) == 0x401)`
    /// -- i.e. some hardware source is both pending and enabled,
    /// SR.IM[2] (hardware-IRQ mask, bit 10) is on, and SR.IEc (global
    /// interrupt enable, bit 0) is on. Software interrupts on IP[0..1]
    /// would also raise via this path on real hardware; the BIOS
    /// doesn't use them, so we don't model that.
    fn should_take_interrupt(&self, bus: &mut Bus) -> bool {
        let sr = self.cop0[12];
        if !(bus.external_interrupt_pending() && (sr & 0x401) == 0x401) {
            return false;
        }
        // R3000A hardware bug -- "interrupts vs GTE commands". If the
        // next instruction about to execute is a GTE cofun (COP2
        // function instruction, opcode 0100_10 with bit 25 set --
        // i.e. top byte masked with 0xFE equals 0x4A), taking the
        // IRQ here gets the GTE instruction executed anyway but
        // also parks EPC pointing at it, so the ISR's return
        // advances PC past the GTE op -- effectively losing it.
        //
        // Reference: `psx-spx`'s "Interrupts vs GTE Commands" section.
        //
        // `peek_instruction` is side-effect-free; it returns `None`
        // for non-code addresses, which we treat as "not a GTE
        // cofun" (games never execute from MMIO).
        if let Some(next) = bus.peek_instruction(self.pc) {
            if (next & 0xfe00_0000) == 0x4a00_0000 {
                return false;
            }
        }
        true
    }

    /// `SYSCALL` -- raise a syscall exception (CAUSE.ExcCode = 8). The
    /// kernel's exception handler services it (critical sections, thread
    /// switches); with the HLE BIOS that handler is guest code in RAM too.
    fn op_syscall(&mut self, pc: u32, in_delay_slot: bool) -> Result<(), ExecutionError> {
        self.enter_exception(ExceptionCode::Syscall, pc, in_delay_slot);
        Ok(())
    }

    /// `BREAK` -- raise a breakpoint exception (CAUSE.ExcCode = 9). Not
    /// hit during normal BIOS boot but cheap to add alongside SYSCALL
    /// since they share the exception-entry plumbing.
    fn op_break(&mut self, pc: u32, in_delay_slot: bool) -> Result<(), ExecutionError> {
        self.enter_exception(ExceptionCode::Break, pc, in_delay_slot);
        Ok(())
    }

    /// Shared exception-entry sequence. Mutates COP0 registers and
    /// stages the exception-vector PC for [`Cpu::step`] to apply.
    ///
    /// - **CAUSE**: *overwrite* with `(ExcCode << 2) | (BD bit) | (IP[2]
    ///   for Interrupt)`. The whole register is rewritten on every
    ///   exception, including the IP bits, so software-side `mfc0 v0, $13`
    ///   reads only ever see what the most recent exception parked there
    ///   (gate-pinned: preserving IP[2], as the architecture does, would
    ///   show `CAUSE = 0x420` instead of `0x20` in syscall handlers and
    ///   shift the compat hashes).
    /// - **SR**: push the 3-level KU/IE stack -- bits `SR[5:0]` become
    ///   `(SR[3:0] << 2)`, with the new current pair (bits 1..0)
    ///   entering kernel-mode / interrupts-disabled.
    /// - **Vector**: `0xBFC0_0180` when `SR.BEV` (bit 22) is set (the
    ///   post-reset default the BIOS boots in), else `0x8000_0080`.
    fn enter_exception(&mut self, code: ExceptionCode, pc: u32, in_delay_slot: bool) {
        self.cursor = Cursor::default();
        let code_bits = (code as u32) & 0x1f;
        self.exception_counts[code_bits as usize] =
            self.exception_counts[code_bits as usize].saturating_add(1);
        // Opt-in fault tracing for guest debugging: every non-IRQ exception
        // with its cause, EPC, and delay-slot flag.
        if !matches!(code, ExceptionCode::Interrupt) && crate::env_flag!("PSOXIDE_TRACE_EXC") {
            eprintln!(
                "[cpu] exception code {} at pc=0x{:08x} bd={}",
                code_bits, pc, in_delay_slot as u32
            );
        }

        let mut cause = code_bits << 2;
        if matches!(code, ExceptionCode::Interrupt) {
            cause |= 1 << 10;
        }
        // Latch `clean_irq_entry` only on the outermost entry (depth
        // 0 → 1) and only if that entry was an IRQ. Nested
        // exceptions inside an IRQ handler don't flip the latch --
        // trace tooling keeps aggregating through them until the
        // outermost RFE brings the depth back to zero.
        if self.isr_depth == 0 {
            self.clean_irq_entry = matches!(code, ExceptionCode::Interrupt);
        }
        self.isr_depth = self.isr_depth.saturating_add(1);
        if in_delay_slot {
            cause |= 1 << 31;
        }
        self.cop0[13] = cause;

        self.cop0[14] = if in_delay_slot {
            pc.wrapping_sub(4)
        } else {
            pc
        };

        let sr = self.cop0[12];
        self.cop0[12] = (sr & !0x3f) | ((sr & 0x0f) << 2);

        let vector = if sr & (1 << 22) != 0 {
            0xbfc0_0180
        } else {
            0x8000_0080
        };
        self.pending_exception_pc = Some(vector);
    }

    #[cfg(feature = "strict-exp2")]
    /// Strict Expansion 2 stores (`bus/exp2_strict.rs`): when the store to `addr`
    /// is beyond the region window, raise the data bus error instead of
    /// letting it reach the bus. The store does not happen; `true` says so.
    #[inline(always)]
    fn store_bus_error(&mut self, addr: u32, bus: &mut Bus) -> bool {
        if !bus.expansion2_store_faults(addr) || self.cache_isolated() {
            return false;
        }
        self.raise_data_bus_error(bus);
        true
    }

    #[cfg(feature = "strict-exp2")]
    /// Raise a data bus error: CAUSE.ExcCode 7, EPC at the faulting
    /// instruction (or its branch when in a delay slot, with BD set), BadVaddr
    /// unchanged.
    #[cold]
    fn raise_data_bus_error(&mut self, bus: &mut Bus) {
        let in_delay_slot = self.executing_in_branch_delay;
        self.enter_exception(ExceptionCode::DataBusError, self.pc, in_delay_slot);
        self.stage_hle_unresolved_exception(bus);
    }

    /// Raise an AdEL or AdES address-error exception. Stores the
    /// offending virtual address in COP0 BadVaddr (cop0[8]) and
    /// hands off to [`Cpu::enter_exception`] with the appropriate
    /// code. The delay-slot flag comes from `executing_in_branch_delay`,
    /// which `step` sets for the instruction it is executing.
    fn raise_address_error(&mut self, code: ExceptionCode, addr: u32, bus: &mut Bus) {
        let in_delay_slot = self.executing_in_branch_delay;
        self.cop0[8] = addr;
        self.enter_exception(code, self.pc, in_delay_slot);
        self.stage_hle_unresolved_exception(bus);
    }

    /// Route a side-loaded EXE's address error through the unresolved-handler
    /// slot A(40h) of the RAM A0 table, when the guest has replaced it. The
    /// interrupted frame goes to the current thread's TCB (`[[0x108]]`),
    /// laid out as psx-spx "BIOS Control Blocks" documents, so existing
    /// homebrew handlers can inspect CAUSE, change the saved return PC, and
    /// return.
    fn stage_hle_unresolved_exception(&mut self, bus: &mut Bus) {
        if !bus.hle_bios_enabled || self.hle_exception_active {
            return;
        }
        let handler = crate::hle_kernel::peek32(bus, crate::hle_bios::UNRESOLVED_HANDLER_PTR);
        let tcb = crate::hle_kernel::current_tcb(bus);
        if handler == 0 || handler == crate::hle_kernel::stub_addr(0, 0x40) || tcb == 0 {
            return;
        }
        use crate::hle_bios::{TCB_CAUSE, TCB_HI, TCB_LO, TCB_REGISTERS, TCB_RETURN_PC, TCB_SR};
        use crate::hle_kernel::poke32;
        for (index, value) in self.gprs.iter().copied().enumerate() {
            poke32(bus, tcb + TCB_REGISTERS + index as u32 * 4, value);
        }
        poke32(bus, tcb + TCB_RETURN_PC, self.cop0[14]);
        poke32(bus, tcb + TCB_HI, self.hi);
        poke32(bus, tcb + TCB_LO, self.lo);
        poke32(bus, tcb + TCB_SR, self.cop0[12]);
        poke32(bus, tcb + TCB_CAUSE, self.cop0[13]);

        self.gprs[31] = crate::hle_bios::EXCEPTION_RETURN_STUB;
        self.pending_exception_pc = Some(handler);
        self.pending_pc = None;
        self.branch_delay_next = false;
        self.pending_load = None;
        self.hle_exception_active = true;
    }

    fn finish_hle_exception(&mut self, bus: &mut Bus) {
        use crate::hle_bios::{TCB_CAUSE, TCB_HI, TCB_LO, TCB_REGISTERS, TCB_RETURN_PC, TCB_SR};
        use crate::hle_kernel::peek32;
        let tcb = crate::hle_kernel::current_tcb(bus);
        for index in 0..32 {
            self.gprs[index] = peek32(bus, tcb + TCB_REGISTERS + index as u32 * 4);
        }
        self.gprs[0] = 0;
        self.hi = peek32(bus, tcb + TCB_HI);
        self.lo = peek32(bus, tcb + TCB_LO);
        self.cop0[13] = peek32(bus, tcb + TCB_CAUSE);
        let saved_sr = peek32(bus, tcb + TCB_SR);
        self.cop0[12] = (saved_sr & !0x0f) | ((saved_sr >> 2) & 0x0f);
        self.pc = peek32(bus, tcb + TCB_RETURN_PC);
        self.pending_pc = None;
        self.branch_delay_next = false;
        self.pending_load = None;
        self.committing_load = None;
        self.pending_exception_pc = None;
        self.hle_exception_active = false;
        self.isr_depth = self.isr_depth.saturating_sub(1);
        if self.isr_depth == 0 {
            self.clean_irq_entry = false;
        }
    }
}

/// R3000A iterative divide latency, in CPU cycles. DIV and DIVU take the
/// same fixed time regardless of operands.
const DIV_CYCLES: u32 = 36;

/// Stall the CPU forward to `deadline` (a [`Bus::cycles`] value) if it has
/// not reached it yet. Shared by the GTE and multiply/divide result
/// interlocks: both compute their result eagerly, and this charges the cycles
/// the CPU would spend waiting for the unit to retire before reading it.
#[inline]
fn stall_to(bus: &mut Bus, deadline: u64) {
    let now = bus.cycles();
    if now < deadline {
        bus.add_cycles((deadline - now) as u32);
    }
}

/// The HI/LO interlock. As [`stall_to`], except that a read arriving one
/// cycle before the unit retires does not stall.
///
/// Measured on a launch PAL console with the hwtest v1.22 gap sweep (records
/// `0x79`-`0x84`, 16 repeats of `multu; k nops; mflo`): with k = m - 1 nops
/// behind a multiply of latency m the pair costs m + 1 cycles, one fewer than
/// with no nops at all, at all three bands (110/126, 158/174, 222/238), and
/// from k = m on the cost is k + 2 as modelled. So the result is readable one
/// cycle sooner than the stalled path suggests, and taking the stall costs a
/// cycle to come out of. Only k = 0 and k = m - 1 are measured below m; the
/// shape between them is assumed flat, as it was before.
#[inline]
fn hilo_stall_to(bus: &mut Bus, deadline: u64) {
    let now = bus.cycles();
    if now + 1 < deadline {
        bus.add_cycles((deadline - now) as u32);
    }
}

/// R3000A multiply latency in CPU cycles. The multiply/divide unit retires
/// faster for small multipliers: 6 cycles when the `rs` operand's magnitude
/// fits in 11 bits, 9 within 20 bits, otherwise the full 13. `signed` selects
/// the MULT (sign-magnitude) versus MULTU (raw) interpretation of `rs`.
#[inline]
fn mult_cycles(rs: u32, signed: bool) -> u32 {
    let magnitude = if signed && (rs as i32) < 0 { !rs } else { rs };
    if magnitude < 0x800 {
        6
    } else if magnitude < 0x10_0000 {
        9
    } else {
        13
    }
}

/// MIPS R3000 exception codes (CAUSE.ExcCode). Only the ones we
/// actively raise are listed; the rest arrive as they're implemented.
#[repr(u8)]
#[derive(Copy, Clone)]
enum ExceptionCode {
    /// External interrupt -- asserted by the IRQ controller. See
    /// [`Cpu::should_take_interrupt`] for the gating logic.
    Interrupt = 0,
    /// AdEL -- load-side address error. Raised by `LH`/`LHU` on a
    /// halfword-misaligned address and by `LW` on a word-misaligned
    /// one. Real BIOS code occasionally relies on this trap to
    /// reject malformed pointers; silent "succeeds with garbage"
    /// is the worst possible failure mode.
    AddressErrorLoad = 4,
    /// AdES -- store-side address error. Raised by `SH`/`SW` for
    /// the equivalent misalignment cases.
    AddressErrorStore = 5,
    /// IBE -- instruction fetch from a non-executable physical region. The
    /// PS1 scratchpad is data-only, so attempting to run a scratch-resident
    /// kernel enters this exception rather than reading its bytes as code.
    InstructionBusError = 6,
    #[cfg(feature = "strict-exp2")]
    /// DBE -- a data access the bus cannot complete. Raised by a store beyond
    /// the Expansion 2 window when strict Expansion 2 stores are on
    /// (`bus/exp2_strict.rs`). BadVaddr is not written: only address errors
    /// record an address.
    DataBusError = 7,
    Syscall = 8,
    Break = 9,
    /// CpU -- selected coprocessor is unavailable. CAUSE.CE is filled by
    /// [`Cpu::raise_coprocessor_unusable`] after the common entry sequence.
    CoprocessorUnusable = 11,
    /// Integer arithmetic overflow -- raised by `ADD`, `ADDI`, and
    /// `SUB` when the signed result doesn't fit in 32 bits. `ADDU`,
    /// `ADDIU`, and `SUBU` are the silently-wrapping variants.
    Overflow = 12,
}

impl Default for Cpu {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::CcDmaMode;

    fn synthetic_bios_with_first_word(word: u32) -> Vec<u8> {
        synthetic_bios_with_words(&[word])
    }

    fn synthetic_bios_with_words(words: &[u32]) -> Vec<u8> {
        let mut bios = vec![0u8; memory::bios::SIZE];
        for (i, word) in words.iter().enumerate() {
            let offset = i * 4;
            bios[offset..offset + 4].copy_from_slice(&word.to_le_bytes());
        }
        bios
    }

    #[test]
    fn reset_state_points_at_bios_reset_vector() {
        let cpu = Cpu::new();
        assert_eq!(cpu.pc(), 0xbfc0_0000);
    }

    #[test]
    fn reset_state_has_zeroed_registers() {
        let cpu = Cpu::new();
        for i in 0..32 {
            assert_eq!(cpu.gpr(i), 0);
        }
    }

    #[test]
    fn cpu_cycle_profile_attributes_stack_loads_without_changing_cycles() {
        let mut cpu = Cpu::new();
        let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
        cpu.pc = 0x8000_1000;
        cpu.cache_control = CACHE_CONTROL_BIOS_NORMAL;
        cpu.gprs[29] = 0x8000_2000;
        bus.write32(0x8000_1000, 0x8fa8_0000); // lw $t0, 0($sp)
        bus.write32(0x8000_2000, 0x1234_5678);
        cpu.set_cpu_cycle_profile_enabled(true);

        let cycles_before = bus.cycles();
        cpu.step(&mut bus).unwrap();
        let profile = cpu.cpu_cycle_profile();

        assert_eq!(profile.issue_cycles, 1);
        assert!(profile.icache_refill_stall_cycles > 0);
        assert!(profile.ram_load_stall_cycles > 0);
        assert_eq!(
            profile.stack_ram_load_stall_cycles,
            profile.ram_load_stall_cycles
        );
        assert_eq!(
            profile.total_profiled_cycles(),
            bus.cycles().saturating_sub(cycles_before)
        );
    }

    /// The conformance report names the store that broke a rule.
    #[cfg(feature = "conformance")]
    #[test]
    fn conformance_hits_carry_the_pc_of_the_store() {
        use crate::conformance::Rule;
        let mut cpu = Cpu::new();
        let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
        cpu.pc = 0x8000_1000;
        cpu.cache_control = CACHE_CONTROL_BIOS_NORMAL;
        cpu.gprs[8] = 0x1f80_1800; // $t0: CD-ROM base
        cpu.gprs[9] = 1; // $t1: index 1
        cpu.gprs[10] = 3; // $t2: the INT3 number written back
        cpu.gprs[11] = 0x1f80_1810; // $t3: GP0
        cpu.gprs[12] = 0x1f00_0000; // $t4: GP0(1Fh)
        let program = [
            0xa109_0000u32, // sb $t1,0($t0)
            0xa10a_0003,    // sb $t2,3($t0)
            0xa10a_0003,    // sb $t2,3($t0)
            0xad6c_0000,    // sw $t4,0($t3)
        ];
        for (i, word) in program.iter().enumerate() {
            bus.write32(0x8000_1000 + 4 * i as u32, *word);
        }
        bus.cdrom.debug_set_irq_flag(0x03);
        cpu.step(&mut bus).unwrap();
        cpu.step(&mut bus).unwrap();
        bus.cdrom.debug_set_irq_flag(0x03);
        cpu.step(&mut bus).unwrap();
        cpu.step(&mut bus).unwrap();
        let report = bus.conformance_report();
        let partial = report.findings[0];
        assert_eq!(partial.rule, Rule::CdAckPartial);
        assert_eq!((partial.hits, partial.first_pc), (2, Some(0x8000_1004)));
        assert_eq!(report.count(Rule::CdAckWithParamReset), 0);
        let gpu = report.findings[2];
        assert_eq!(gpu.rule, Rule::GpuIrqCommand);
        assert_eq!((gpu.hits, gpu.first_pc), (1, Some(0x8000_100c)));
        assert!(!bus.conformance_wants_pc());
    }

    #[test]
    fn cpu_cycle_profile_attributes_muldiv_interlocks() {
        let mut cpu = Cpu::new();
        let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
        cpu.pc = 0x8000_1000;
        cpu.cache_control = CACHE_CONTROL_BIOS_NORMAL;
        cpu.gprs[8] = 7;
        cpu.gprs[9] = 9;
        bus.write32(0x8000_1000, (8 << 21) | (9 << 16) | 0x18); // mult $t0, $t1
        bus.write32(0x8000_1004, (10 << 11) | 0x12); // mflo $t2
        cpu.set_cpu_cycle_profile_enabled(true);

        cpu.step(&mut bus).unwrap();
        cpu.step(&mut bus).unwrap();
        let profile = cpu.cpu_cycle_profile();

        assert_eq!(profile.issue_cycles, 2);
        assert!(profile.muldiv_interlock_stall_cycles > 0);
        assert_eq!(cpu.gpr(10), 63);
    }

    #[test]
    fn a_polled_system_clock_counter_loses_no_ticks_to_its_own_read_stalls() {
        // hwtest v2.1 on a console: Timer 2 polled by a loop of 6 or 14
        // instructions counted every clock of the wait. Summed over a loop the
        // steps between reads must equal the bus clocks that went by.
        for (mode, divisor) in [(0u32, 1u64), (0x0200, 8)] {
            let mut cpu = Cpu::new();
            let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
            cpu.cache_control = CACHE_CONTROL_BIOS_NORMAL;
            bus.write32(0x1f80_1124, mode);
            cpu.gprs[8] = 0x1f80_1120;
            // lw $t1, 0($t0); nop; addu $t3,$t3,$t2; subu $t2,$t1,$t4;
            // andi $t2,$t2,0xFFFF; bne $zero,$zero (never) ; move $t4,$t1; j back
            let program = [
                0x8d09_0000u32, // lw $t1,0($t0)
                0x0000_0000,    // nop
                0x016a_5821,    // addu $t3,$t3,$t2
                0x0124_5023,    // subu $t2,$t1,$a0
                0x314a_ffff,    // andi $t2,$t2,0xffff
                0x0120_2021,    // move $a0,$t1
                0x0800_0400,    // j 0x1000
                0x0000_0000,    // nop (delay slot)
            ];
            for (i, word) in program.iter().enumerate() {
                bus.write32(0x8000_1000 + 4 * i as u32, *word);
            }
            cpu.pc = 0x8000_1000;
            for _ in 0..16 {
                cpu.step(&mut bus).unwrap();
            }
            let first_cycles = bus.cycles();
            cpu.gprs[11] = 0;
            for _ in 0..8 * 5000 {
                cpu.step(&mut bus).unwrap();
            }
            let elapsed = bus.cycles() - first_cycles;
            let seen = u64::from(cpu.gpr(11));
            let due = elapsed / divisor;
            assert!(
                seen.abs_diff(due) <= 3 * 24,
                "mode {mode:#x}: {seen} ticks seen of {due} clocks gone"
            );
        }
    }

    #[test]
    fn mtlo_and_mthi_cancel_a_running_multiply_interlock() {
        // hwtest v2.1 records 0x1D5-0x1D8: 16 `multu; mtlo; mflo` (or the HI
        // pair) take the same 94 clocks whether the multiplier is small or
        // large, because the move cancels the wait.
        for (mt, mf) in [(0x0100_0013u32, 0x0000_5012u32), (0x0100_0011, 0x0000_5010)] {
            let mut cpu = Cpu::new();
            let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
            cpu.cache_control = CACHE_CONTROL_BIOS_NORMAL;
            cpu.gprs[8] = 0x7fff_ffff;
            cpu.gprs[9] = 3;
            bus.write32(0x8000_1000, 0x0109_0019); // multu $t0,$t1
            bus.write32(0x8000_1004, mt); // mtlo/mthi $t0
            bus.write32(0x8000_1008, mf); // mflo/mfhi $t2
            cpu.pc = 0x8000_1000;
            cpu.step(&mut bus).unwrap();
            cpu.step(&mut bus).unwrap();
            let before = bus.cycles();
            cpu.step(&mut bus).unwrap();
            assert!(
                bus.cycles() - before <= 2,
                "the read waited for the multiply"
            );
            assert_eq!(cpu.gpr(10), 0x7fff_ffff);
        }
    }

    #[test]
    fn fetch_returns_first_bios_word() {
        // Real stock BIOSes (SCPH1001 / 5500 / 5501 / 5502) all begin with
        // `lui $t0, 0x0013` = 0x3C08_0013 as part of cache-control init.
        let mut bus = Bus::new(synthetic_bios_with_first_word(0x3c08_0013)).unwrap();
        let mut cpu = Cpu::new();
        assert_eq!(cpu.fetch(&mut bus), 0x3c08_0013);
    }

    #[test]
    fn cached_aliases_share_stale_code_while_kseg1_bypasses() {
        let mut cpu = Cpu::new();
        let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
        bus.write32(0x0000_1000, 0x1111_1111);
        cpu.cache_control = CACHE_CONTROL_IS1 | (3 << CACHE_CONTROL_IBLKSZ_SHIFT);

        cpu.pc = 0x8000_1000;
        assert_eq!(cpu.fetch(&mut bus), 0x1111_1111);
        bus.write32(0xa000_1000, 0x2222_2222);

        cpu.pc = 0x0000_1000;
        assert_eq!(cpu.fetch(&mut bus), 0x1111_1111);
        cpu.pc = 0xa000_1000;
        assert_eq!(cpu.fetch(&mut bus), 0x2222_2222);
    }

    #[test]
    fn isolated_tag_clear_invalidates_a_cached_line() {
        let mut cpu = Cpu::new();
        let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
        bus.write32(0x0000_2000, 0x3333_3333);
        cpu.cache_control = CACHE_CONTROL_IS1 | (3 << CACHE_CONTROL_IBLKSZ_SHIFT);
        cpu.pc = 0x8000_2000;
        assert_eq!(cpu.fetch(&mut bus), 0x3333_3333);

        bus.write32(0xa000_2000, 0x4444_4444);
        cpu.cop0[12] |= 1 << 16;
        cpu.cache_control |= CACHE_CONTROL_TAG;
        cpu.write_word(0x8000_2000, 0, &mut bus);
        cpu.cop0[12] &= !(1 << 16);
        cpu.cache_control &= !CACHE_CONTROL_TAG;

        assert_eq!(cpu.fetch(&mut bus), 0x4444_4444);
    }

    #[test]
    fn cache_control_word_access_latches_and_reads_hardwired_bits() {
        let mut cpu = Cpu::new();
        let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
        cpu.write_word(memory::cache_control::ADDR, u32::MAX, &mut bus);
        assert_eq!(
            cpu.read_word(memory::cache_control::ADDR, &mut bus),
            !((1 << 6) | (1 << 10))
        );
    }

    #[test]
    fn seed_from_exe_invalidates_stale_instruction_cache() {
        let mut cpu = Cpu::new();
        let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
        bus.write32(0x3000, 0x5555_5555);
        cpu.cache_control = CACHE_CONTROL_IS1 | (3 << CACHE_CONTROL_IBLKSZ_SHIFT);
        cpu.pc = 0x8000_3000;
        assert_eq!(cpu.fetch(&mut bus), 0x5555_5555);
        bus.write32(0xa000_3000, 0x6666_6666);

        cpu.seed_from_exe(0x8000_3000, 0, None);
        assert_eq!(cpu.read_cache_control(), CACHE_CONTROL_BIOS_NORMAL);
        assert_eq!(cpu.fetch(&mut bus), 0x6666_6666);
    }

    #[test]
    fn seed_from_exe_enables_cop2_like_the_bios_shell() {
        let mut cpu = Cpu::new();
        cpu.cop0[12] = 0x401;

        cpu.seed_from_exe(0x8000_3000, 0, None);

        assert_eq!(cpu.cop0[12], 0x4000_0401);
    }

    #[test]
    fn nclip_cpu_only_poison_sequence_matches_v3_and_v218() {
        // HWTEST v3 run 4F28 and both v2.18 runs. Direct SXY writes,
        // NCLIP, swapped far vertices, NCLIP, then restore and read at +2.
        // Scene B leaves SXY2 equal to scene C's second vertex. This
        // controls both halves of case 139 without seeding internal flags.
        let mut cpu = Cpu::new();
        cpu.cop0[12] |= 1 << 30;
        let mut code = Vec::new();
        let mut issue = |vertices: &[(u32, u32)], gap, read: u32| {
            for &(rd, value) in vertices {
                let rd = rd + 4;
                code.extend([
                    0x3c00_0000 | (rd << 16) | (value >> 16),
                    0x3400_0000 | (rd << 21) | (rd << 16) | (value & 0xffff),
                ]);
            }
            for &(rd, _) in vertices {
                // Move to t0, MTC2. One instruction between SXY1 and SXY2.
                code.extend([0x0000_4025 | ((rd + 4) << 21), 0x4888_0000 | (rd << 11)]);
            }
            code.push(0x4a00_0006);
            code.extend(std::iter::repeat_n(0, gap));
            code.extend([0x4800_c000 | (read << 16), 0]); // MFC2 MAC0, load delay
        };
        for (v0, v1, v2, reg) in [
            (0x006e_0095, 0xffe2_0094, 0xffde_00dc, 9),
            (0x0073_00d5, 0xffde_00dc, 0xffd8_0130, 11),
            (0x0079_011f, 0xffd8_0130, 0xffd2_0194, 13),
        ] {
            issue(&[(12, v0), (13, v1), (14, v2)], 64, reg);
            issue(&[(13, v2), (14, v1)], 64, 0);
            issue(&[(13, v1), (14, v2)], 2, reg + 1);
        }
        issue(&[(12, 0), (13, 10), (14, 10 << 16)], 64, 0);
        issue(&[(13, 10 << 16), (14, 10)], 64, 0);
        issue(&[(12, 0), (13, 10), (14, 10 << 16)], 2, 15);
        let mut bus = Bus::new(synthetic_bios_with_words(&code)).unwrap();
        for _ in code {
            cpu.step(&mut bus).unwrap();
        }
        assert_eq!(cpu.gprs[10], 0xac4);
        assert_eq!(cpu.gprs[12], 0x1026);
        assert_eq!(&cpu.gprs[13..=14], &[0x165a; 2]);
        assert_eq!(cpu.gprs[15], 0);
    }

    #[test]
    fn nclip_input_phase_matches_scph_9002() {
        // v2.28 run 74D0, records AE4..AF5. AVSZ3 separates these direct
        // writes from the RTPT history cases. Execute both MAC0 reads, so
        // an incorrect early product cannot masquerade as result latency.
        for k in 0..18 {
            let prior_x = if k & 1 == 0 { 404 } else { 304 };
            let prior_y = if k & 2 == 0 { -46i16 } else { -40 };
            let mut cpu = Cpu::new();
            cpu.cop0[12] |= 1 << 30; // enable COP2
            cpu.gprs[8] = 0x0079_011f;
            cpu.gprs[9] = 0xffd8_0130;
            cpu.gprs[10] = 0xffd2_0194;
            cpu.gprs[12] = prior_x | ((prior_y as u32) << 16);
            let mut code = vec![0x4888_6000, 0x4889_6800, 0x488c_7000];
            code.extend([0; 4]);
            code.push(0x4a00_002d); // AVSZ3
            code.extend([0; 16]);
            if k < 16 {
                code.extend([0x4889_6800, 0x488a_7000]);
            } else {
                code.extend([0x4888_7800, 0x4889_7800, 0x488a_7800]);
            }
            let gap = if k < 16 {
                [0, 1, 2, 4][k / 4]
            } else {
                [0, 4][k - 16]
            };
            code.extend(std::iter::repeat_n(0, gap));
            code.extend([0x4a00_0006, 0, 0, 0x480b_c000, 0]);
            code.extend([0; 32]);
            code.extend([0x480d_c000, 0]);
            let mut bus = Bus::new(synthetic_bios_with_words(&code)).unwrap();
            for _ in &code {
                cpu.step(&mut bus).unwrap();
            }
            let expected = if k < 4 {
                [15998, 3898, 17822, 5722][k]
            } else {
                15998
            };
            assert_eq!(
                [cpu.gprs[11], cpu.gprs[13]],
                [expected; 2],
                "probe {:X}",
                0xae4 + k
            );
        }
    }

    #[test]
    fn nclip_uses_previous_sxy2_x_in_early_pipeline_stage() {
        let mut cpu = Cpu::new();
        let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
        // Scene A, immediately following scene C. Hardware returned 0x7674:
        // current terms plus SY0 * (previous SX2 - current SX1).
        cpu.cop2.write_data(12, 0x006e_0095);
        cpu.cop2.write_data(13, 0xffe2_0094);
        cpu.cop2.write_data(14, 0xffd2_0194); // previous scene-C SXY2
        cpu.gte_nclip_rtpt_history = true;
        cpu.gte_nclip_history_tick = 0;
        cpu.gte_sxy_write_tick[0] = 6;
        cpu.gte_sxy_write_tick[1] = 8;
        cpu.gprs[8] = 0xffde_00dc; // new scene-A SXY2
        cpu.tick = 10;
        cpu.op_mtc2(0x4888_7000, &bus).unwrap();
        cpu.tick = 12;

        cpu.dispatch_cop2(0x4a00_0006, &mut bus).unwrap();

        assert_eq!(cpu.cop2.read_data(24), 0x0000_7674);
    }

    #[test]
    fn nclip_sxy_write_cadence_controls_early_y_forwarding() {
        let run = |write_gap: u64| {
            let mut cpu = Cpu::new();
            let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
            // RTPT-E's settled SXY2 is (-36, -152). Scene A overwrites all
            // three SXY registers before NCLIP using either of the two exact
            // instruction cadences found in the burned executable.
            cpu.cop2.write_data(14, 0xff68_ffdc);
            cpu.gte_nclip_rtpt_history = true;
            for (index, (rd, value)) in [
                (12u8, 0x006e_0095),
                (13u8, 0xffe2_0094),
                (14u8, 0xffde_00dc),
            ]
            .into_iter()
            .enumerate()
            {
                cpu.gprs[8] = value;
                cpu.tick = 10 + index as u64 * write_gap;
                cpu.op_mtc2(0x4888_0000 | (u32::from(rd) << 11), &bus)
                    .unwrap();
            }
            cpu.tick += 1;
            cpu.dispatch_cop2(0x4a00_0006, &mut bus).unwrap();
            cpu.cop2.read_data(24)
        };

        // Packed writes forward the new Y but not X; spaced writes retain
        // both components for the early positive products.
        assert_eq!(run(2), 0xffff_b964);
        assert_eq!(run(3), 0xffff_752c);
    }

    #[test]
    fn nclip_without_rtpt_history_uses_previous_sxy2_y() {
        let mut cpu = Cpu::new();
        let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
        cpu.cop2.write_data(14, 0); // previous SXY2.y
        for (index, (rd, value)) in [
            (12u8, 0x0000_0000),
            (13u8, 0x0000_000a),
            (14u8, 0x000a_0000),
        ]
        .into_iter()
        .enumerate()
        {
            cpu.gprs[8] = value;
            cpu.tick = 10 + index as u64 * 2;
            cpu.op_mtc2(0x4888_0000 | (u32::from(rd) << 11), &bus)
                .unwrap();
        }
        cpu.tick += 1;
        cpu.dispatch_cop2(0x4a00_0006, &mut bus).unwrap();

        assert_eq!(cpu.cop2.read_data(24), 0);
    }

    #[test]
    fn nclip_forwards_y_from_overwritten_transform_sxy2() {
        let mut cpu = Cpu::new();
        let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
        cpu.cop2.write_data(14, 0x007c_001a);
        cpu.gte_sxy2_from_transform = true;
        for (index, (rd, value)) in [
            (12u8, 0x0000_0000),
            (13u8, 0x0000_000a),
            (14u8, 0x000a_0000),
        ]
        .into_iter()
        .enumerate()
        {
            cpu.gprs[8] = value;
            cpu.tick = 10 + index as u64 * 2;
            cpu.op_mtc2(0x4888_0000 | (u32::from(rd) << 11), &bus)
                .unwrap();
        }
        cpu.tick += 1;
        cpu.dispatch_cop2(0x4a00_0006, &mut bus).unwrap();

        assert_eq!(cpu.cop2.read_data(24), 100);
    }

    #[test]
    fn lzcr_is_stale_until_two_instructions_after_the_write() {
        // 2026-08-07 console capture (conformance 0x79 vs 0x7A-0x7D): one
        // intervening instruction still reads the prior count; two settle.
        let mut cpu = Cpu::new();
        let bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
        cpu.cop2.write_data(30, 0x00ff_ffff); // old LZCR = 8
        cpu.gprs[8] = 1; // new LZCR = 31
        cpu.tick = 10;
        cpu.op_mtc2(0x4888_f000, &bus).unwrap();

        cpu.tick = 11;
        assert_eq!(cpu.gte_read_data_latency(&bus, 31), 8);
        cpu.tick = 12;
        assert_eq!(cpu.gte_read_data_latency(&bus, 31), 8);
        cpu.tick = 13;
        assert_eq!(cpu.gte_read_data_latency(&bus, 31), 31);
    }

    #[test]
    fn immediate_mtc2_mac_write_wins_same_component_command_writeback() {
        let mut cpu = Cpu::new();
        let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
        cpu.cop2.write_control(0, 0x1000);
        cpu.cop2.write_control(2, 0x2000);
        cpu.cop2.write_control(4, 0x3000);
        cpu.cop2.write_data(9, 0x0400);
        cpu.cop2.write_data(10, 0x0500);
        cpu.cop2.write_data(11, 0x0600);
        cpu.gprs[8] = 0;
        cpu.tick = 10;
        cpu.op_mtc2(0x4888_d800, &bus).unwrap(); // MTC2 $t0, MAC3
        cpu.tick = 11;

        cpu.dispatch_cop2(0x4a08_000c, &mut bus).unwrap(); // OP sf=1

        assert_eq!(cpu.cop2.read_data(25), 0xffff_fd00);
        assert_eq!(cpu.cop2.read_data(26), 0x0000_0600);
        assert_eq!(cpu.cop2.read_data(27), 0x0000_0000);
    }

    #[test]
    fn immediate_mtc2_ir3_reaches_op_after_first_mac_row() {
        let mut cpu = Cpu::new();
        let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
        cpu.cop2.write_control(0, 0x1000);
        cpu.cop2.write_control(2, 0x2000);
        cpu.cop2.write_control(4, 0x3000);
        cpu.cop2.write_data(9, 0x0400);
        cpu.cop2.write_data(10, 0x0500);
        cpu.cop2.write_data(11, 0x01d2); // architectural SQR result = 466
        cpu.gte_last_mtc2_ir3 = 0x0567; // prior CPU-written SQR input
        cpu.gprs[8] = 0x0600;
        cpu.tick = 10;
        cpu.op_mtc2(0x4888_5800, &bus).unwrap(); // MTC2 $t0, IR3
        cpu.tick = 11;

        cpu.dispatch_cop2(0x4a08_000c, &mut bus).unwrap();

        assert_eq!(cpu.cop2.read_data(25), 0xffff_fbce);
        assert_eq!(cpu.cop2.read_data(26), 0x0000_0600);
        assert_eq!(cpu.cop2.read_data(27), 0xffff_fd00);
    }

    #[test]
    fn hle_flush_cache_invalidates_stale_code() {
        let mut cpu = Cpu::new();
        let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
        bus.enable_hle_bios();
        bus.write32(0x2_4000, 0x7777_7777);
        cpu.cache_control = CACHE_CONTROL_IS1 | (3 << CACHE_CONTROL_IBLKSZ_SHIFT);
        cpu.pc = 0x8002_4000;
        assert_eq!(cpu.fetch(&mut bus), 0x7777_7777);
        bus.write32(0xa002_4000, 0x8888_8888);

        cpu.pc = 0xa0;
        cpu.gprs[9] = 0x44;
        cpu.gprs[31] = 0x8002_4000;
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.pc(), 0x8002_4000);
        assert_eq!(cpu.fetch(&mut bus), 0x8888_8888);
    }

    /// DMA2 mid linked-list walk: CHCR busy, linked-list sync, from RAM.
    fn start_fake_dma2_walk(bus: &mut Bus) {
        bus.fake_busy_dma_channel(2, 0x000a_2b4c, 0x0100_0401);
    }

    /// A CPU as the BIOS leaves it: `cache_control` at its normal value.
    fn booted_cpu() -> Cpu {
        let mut cpu = Cpu::new();
        cpu.cache_control = CACHE_CONTROL_BIOS_NORMAL;
        cpu
    }

    fn tripwire_message(run: impl FnOnce() + std::panic::UnwindSafe) -> Option<String> {
        let error = std::panic::catch_unwind(run).err()?;
        error
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| error.downcast_ref::<&str>().map(|s| (*s).to_string()))
    }

    #[test]
    fn cache_control_bus_bits_change_under_a_busy_dma_channel_is_a_hazard() {
        let mut cpu = booted_cpu();
        let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
        bus.set_cc_dma_mode(CcDmaMode::Fail);
        start_fake_dma2_walk(&mut bus);
        cpu.pc = 0xa001_166c;
        // The SDK flush's first write: 0x1E988 -> 0x804 clears bits 13..16, 7, 3.
        let message = tripwire_message(std::panic::AssertUnwindSafe(|| {
            cpu.write_word(memory::cache_control::ADDR, 0x804, &mut bus)
        }))
        .expect("a bus-bit change under a busy DMA2 must trip");
        assert!(message.contains("CC_DMA_HAZARD"), "{message}");
        assert!(message.contains("pc=0xa001166c"), "{message}");
        assert!(message.contains("0x1e988 -> 0x00804"), "{message}");
        assert!(message.contains("DMA2[MADR=0x000a2b4c"), "{message}");
        assert!(message.contains("CHCR=0x01000401"), "{message}");
    }

    #[test]
    fn cache_control_byte_and_half_writes_trip_too() {
        for write in [0u8, 1] {
            let mut cpu = booted_cpu();
            let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
            bus.set_cc_dma_mode(CcDmaMode::Fail);
            start_fake_dma2_walk(&mut bus);
            let message = tripwire_message(std::panic::AssertUnwindSafe(|| {
                // Byte 1 holds bits 8..15, so clearing it drops bits 13..15.
                if write == 0 {
                    cpu.write_byte(memory::cache_control::ADDR + 1, 0, &mut bus)
                } else {
                    cpu.write_half(memory::cache_control::ADDR, 0x0804, &mut bus)
                }
            }));
            assert!(message.is_some(), "write kind {write} must trip");
        }
    }

    #[test]
    fn cache_control_changes_that_are_safe_do_not_trip() {
        let mut cpu = booted_cpu();
        let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
        bus.set_cc_dma_mode(CcDmaMode::Fail);
        start_fake_dma2_walk(&mut bus);
        // Same value, and toggling only TAG (bit 2) and IS1 (bit 11): not bus bits.
        cpu.write_word(
            memory::cache_control::ADDR,
            CACHE_CONTROL_BIOS_NORMAL,
            &mut bus,
        );
        cpu.write_word(
            memory::cache_control::ADDR,
            CACHE_CONTROL_BIOS_NORMAL ^ CACHE_CONTROL_TAG ^ CACHE_CONTROL_IS1,
            &mut bus,
        );
        assert_eq!(bus.cc_dma_hits(), 0);
    }

    #[test]
    fn cache_control_flush_with_every_dma_channel_idle_does_not_trip() {
        let mut cpu = booted_cpu();
        let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
        bus.set_cc_dma_mode(CcDmaMode::Fail);
        cpu.write_word(memory::cache_control::ADDR, 0x804, &mut bus);
        cpu.write_word(
            memory::cache_control::ADDR,
            CACHE_CONTROL_BIOS_NORMAL,
            &mut bus,
        );
        assert_eq!(bus.cc_dma_hits(), 0);
    }

    #[test]
    fn every_dma_channel_counts_as_busy() {
        for ch in 0..7 {
            let mut cpu = booted_cpu();
            let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
            bus.set_cc_dma_mode(CcDmaMode::Fail);
            bus.fake_busy_dma_channel(ch, 0, 1 << 24);
            let tripped = tripwire_message(std::panic::AssertUnwindSafe(|| {
                cpu.write_word(memory::cache_control::ADDR, 0x804, &mut bus)
            }));
            assert!(tripped.is_some(), "channel {ch} busy must trip");
        }
    }

    #[test]
    fn setting_status_isolate_cache_under_a_busy_dma_channel_is_a_hazard() {
        // mtc0 $t0, $12 at the BIOS entry, with IsC in $t0.
        let mut cpu = booted_cpu();
        let mut bus = Bus::new(synthetic_bios_with_first_word(0x4088_6000)).unwrap();
        bus.set_cc_dma_mode(CcDmaMode::Fail);
        start_fake_dma2_walk(&mut bus);
        cpu.pc = 0xbfc0_0000;
        cpu.gprs[8] = 1 << 16;
        let message = tripwire_message(std::panic::AssertUnwindSafe(|| {
            let _ = cpu.step(&mut bus);
        }))
        .expect("setting IsC under a busy DMA2 must trip");
        assert!(message.contains("CC_DMA_HAZARD"), "{message}");
        assert!(message.contains("pc=0xbfc00000"), "{message}");
        assert!(message.contains("IsC set"), "{message}");

        // Clearing IsC, or writing SR with IsC already set, is not the hazard.
        let mut cpu = booted_cpu();
        let mut bus = Bus::new(synthetic_bios_with_first_word(0x4088_6000)).unwrap();
        bus.set_cc_dma_mode(CcDmaMode::Fail);
        start_fake_dma2_walk(&mut bus);
        cpu.pc = 0xbfc0_0000;
        cpu.cop0[12] = 1 << 16;
        cpu.gprs[8] = 1 << 16;
        let _ = cpu.step(&mut bus);
        assert_eq!(bus.cc_dma_hits(), 0);
    }

    #[test]
    fn hle_flush_cache_under_a_busy_dma_channel_is_a_hazard() {
        let mut cpu = booted_cpu();
        let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
        bus.enable_hle_bios();
        bus.set_cc_dma_mode(CcDmaMode::Fail);
        start_fake_dma2_walk(&mut bus);
        cpu.pc = 0xa0;
        cpu.gprs[9] = 0x44;
        cpu.gprs[31] = 0x8007_f3b0;
        let message = tripwire_message(std::panic::AssertUnwindSafe(|| {
            let _ = cpu.step(&mut bus);
        }))
        .expect("HLE FlushCache under a busy DMA2 must trip");
        assert!(message.contains("HLE A(44h) FlushCache"), "{message}");
        assert!(message.contains("ra=0x8007f3b0"), "{message}");

        // With the walk finished the same call is fine.
        let mut cpu = booted_cpu();
        let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
        bus.enable_hle_bios();
        bus.set_cc_dma_mode(CcDmaMode::Fail);
        cpu.pc = 0xa0;
        cpu.gprs[9] = 0x44;
        cpu.gprs[31] = 0x8007_f3b0;
        cpu.step(&mut bus).unwrap();
        assert_eq!(bus.cc_dma_hits(), 0);
    }

    #[test]
    fn warn_mode_counts_without_panicking_and_off_mode_ignores() {
        let mut cpu = booted_cpu();
        let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
        start_fake_dma2_walk(&mut bus);
        bus.set_cc_dma_mode(CcDmaMode::Off);
        cpu.write_word(memory::cache_control::ADDR, 0x804, &mut bus);
        assert_eq!(bus.cc_dma_hits(), 0);
        bus.set_cc_dma_mode(CcDmaMode::Warn);
        cpu.write_word(
            memory::cache_control::ADDR,
            CACHE_CONTROL_BIOS_NORMAL,
            &mut bus,
        );
        cpu.write_word(memory::cache_control::ADDR, 0x804, &mut bus);
        assert_eq!(bus.cc_dma_hits(), 2);
    }

    #[test]
    fn inject_mode_returns_the_dma_word_for_the_next_bus_fetch_only() {
        let mut cpu = booted_cpu();
        let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
        bus.set_cc_dma_mode(CcDmaMode::Inject);
        // The console's wild fetch: a list header read as a `j`.
        bus.write32(0x000a_2b4c, 0x090a_2b4d);
        bus.write32(0x0000_2000, 0x1111_1111);
        bus.write32(0x0000_2004, 0x2222_2222);
        bus.fake_busy_dma_channel(2, 0x000a_2b4c, 0x0100_0401);
        cpu.write_word(memory::cache_control::ADDR, 0x804, &mut bus);
        assert_eq!(bus.cc_dma_hits(), 1);
        cpu.pc = 0xa000_2000; // KSEG1: always a bus fetch
        assert_eq!(cpu.fetch(&mut bus), 0x090a_2b4d);
        assert_eq!(cpu.fetch(&mut bus), 0x1111_1111, "one fetch only");
        cpu.pc = 0xa000_2004;
        assert_eq!(cpu.fetch(&mut bus), 0x2222_2222);
    }

    #[test]
    fn warn_mode_never_changes_a_fetch() {
        let mut cpu = booted_cpu();
        let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
        bus.set_cc_dma_mode(CcDmaMode::Warn);
        bus.write32(0x000a_2b4c, 0x090a_2b4d);
        bus.write32(0x0000_2000, 0x1111_1111);
        bus.fake_busy_dma_channel(2, 0x000a_2b4c, 0x0100_0401);
        cpu.write_word(memory::cache_control::ADDR, 0x804, &mut bus);
        cpu.pc = 0xa000_2000;
        assert_eq!(cpu.fetch(&mut bus), 0x1111_1111);
    }

    #[test]
    fn cc_dma_mode_parses_the_env_values() {
        assert_eq!(CcDmaMode::parse(None), CcDmaMode::Off);
        assert_eq!(CcDmaMode::parse(Some("0")), CcDmaMode::Off);
        assert_eq!(CcDmaMode::parse(Some("1")), CcDmaMode::Fail);
        assert_eq!(CcDmaMode::parse(Some("fail")), CcDmaMode::Fail);
        assert_eq!(CcDmaMode::parse(Some("warn")), CcDmaMode::Warn);
        assert_eq!(CcDmaMode::parse(Some("inject")), CcDmaMode::Inject);
    }

    #[test]
    fn strict_hle_stops_at_an_unimplemented_call_without_side_effects() {
        let mut cpu = Cpu::new();
        let mut bus = Bus::new_without_bios();
        bus.enable_hle_bios();
        bus.set_hle_strict(true);
        cpu.pc = 0xa0;
        cpu.gprs[2] = 0x1234_5678;
        cpu.gprs[9] = 0x3a; // _exit
        cpu.gprs[31] = 0x8001_0000;
        let cycles = bus.cycles();
        let err = cpu.step(&mut bus).unwrap_err();
        assert_eq!(
            err,
            ExecutionError::HleUnimplemented {
                table: 'A',
                func: 0x3a,
                name: "_exit",
                ra: 0x8001_0000,
            }
        );
        assert_eq!(cpu.pc(), 0xa0);
        assert_eq!(cpu.gprs[2], 0x1234_5678);
        assert_eq!(bus.cycles(), cycles);

        // Without strict mode the same call returns 0 and resumes at $ra.
        bus.set_hle_strict(false);
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.pc(), 0x8001_0000);
        assert_eq!(cpu.gprs[2], 0);
    }

    #[test]
    fn step_executes_lui_and_advances_pc() {
        // lui $t0, 0x0013 → $t0 = 0x0013_0000, PC += 4
        let mut bus = Bus::new(synthetic_bios_with_first_word(0x3c08_0013)).unwrap();
        let mut cpu = Cpu::new();
        let record = cpu.step_traced(&mut bus).expect("lui decodes");

        assert_eq!(record.pc, 0xbfc0_0000);
        assert_eq!(record.instr, 0x3c08_0013);
        assert_eq!(record.gprs[8], 0x0013_0000); // $t0
                                                 // Reset-vector execution is uncached: 32 BIOS word stalls plus
                                                 // the instruction's one issue cycle.
        assert_eq!(record.tick, 33);
        assert_eq!(cpu.pc(), 0xbfc0_0004);
    }

    #[test]
    fn lui_to_r0_is_silently_discarded() {
        // lui $0, 0xDEAD -- writing to $0 must leave it at zero.
        // opcode=0x0F, rt=0, imm=0xDEAD → 0x3C00_DEAD
        let mut bus = Bus::new(synthetic_bios_with_first_word(0x3c00_dead)).unwrap();
        let mut cpu = Cpu::new();
        let record = cpu.step_traced(&mut bus).expect("lui to r0 decodes");
        assert_eq!(record.gprs[0], 0);
    }

    #[test]
    fn disabled_cop1_raises_coprocessor_unusable_with_ce() {
        // COP1 is absent and SR.CU1 starts clear.
        let mut bus = Bus::new(synthetic_bios_with_first_word(0x4400_0000)).unwrap();
        let mut cpu = Cpu::new();
        cpu.step(&mut bus)
            .expect("CpU is an architectural exception");
        assert_eq!((cpu.cop0[13] >> 2) & 0x1f, 11);
        assert_eq!((cpu.cop0[13] >> 28) & 3, 1);
        assert_eq!(cpu.cop0[14], 0xbfc0_0000);
        assert_eq!(cpu.pc(), 0x8000_0080);
    }

    #[test]
    fn enabled_absent_coprocessors_and_invalid_fields_are_inert() {
        for (word, cu_bit) in [
            (0x4400_0000, 29), // COP1 valid-looking operation
            (0x4be0_0000, 30), // COP2 operation field 0x1f
            (0x4c00_0000, 31), // COP3 valid-looking operation
        ] {
            let mut bus = Bus::new(synthetic_bios_with_first_word(word)).unwrap();
            let mut cpu = Cpu::new();
            cpu.cop0[12] |= 1 << cu_bit;
            cpu.step(&mut bus).expect("enabled encoding is inert");
            assert_eq!(cpu.pc(), 0xbfc0_0004);
            assert_eq!((cpu.cop0[13] >> 2) & 0x1f, 0);
        }

        // COP0 is usable in kernel mode even with CU0 clear, including its
        // otherwise unassigned operation fields.
        let mut bus = Bus::new(synthetic_bios_with_first_word(0x43e0_0000)).unwrap();
        let mut cpu = Cpu::new();
        cpu.step(&mut bus)
            .expect("kernel COP0 invalid field is inert");
        assert_eq!(cpu.pc(), 0xbfc0_0004);
    }

    #[test]
    fn coprocessor_memory_opcodes_obey_cu_bits() {
        // SWC0 $1,0($zero) traps with CU0 clear even in kernel mode.
        let mut bus = Bus::new(synthetic_bios_with_first_word(0xe001_0000)).unwrap();
        let mut cpu = Cpu::new();
        cpu.step(&mut bus).expect("disabled SWC0 raises CpU");
        assert_eq!((cpu.cop0[13] >> 2) & 0x1f, 11);
        assert_eq!((cpu.cop0[13] >> 28) & 3, 0);

        // Enabling CU0 accepts the same unsupported data-path operation.
        let mut bus = Bus::new(synthetic_bios_with_first_word(0xe001_0000)).unwrap();
        let mut cpu = Cpu::new();
        cpu.cop0[12] |= 1 << 28;
        cpu.step(&mut bus).expect("enabled SWC0 is inert");
        assert_eq!(cpu.pc(), 0xbfc0_0004);

        // SWC3 reports CE=3 when CU3 is clear.
        let mut bus = Bus::new(synthetic_bios_with_first_word(0xec01_0000)).unwrap();
        let mut cpu = Cpu::new();
        cpu.step(&mut bus).expect("disabled SWC3 raises CpU");
        assert_eq!((cpu.cop0[13] >> 2) & 0x1f, 11);
        assert_eq!((cpu.cop0[13] >> 28) & 3, 3);
    }

    #[test]
    fn nop_advances_pc_without_side_effects() {
        // SLL $0, $0, 0 encodes a NOP.
        let mut bus = Bus::new(synthetic_bios_with_first_word(0x0000_0000)).unwrap();
        let mut cpu = Cpu::new();
        let record = cpu.step_traced(&mut bus).expect("nop decodes");
        assert_eq!(cpu.pc(), 0xbfc0_0004);
        assert!(record.gprs.iter().all(|&v| v == 0));
    }

    #[test]
    fn ori_zero_extends_immediate() {
        // ori $t0, $t1, 0xABCD; opcode=0x0D, rs=9, rt=8, imm=0xABCD
        // Encoding: (0x0D << 26) | (9 << 21) | (8 << 16) | 0xABCD = 0x352 8ABCD
        let mut bus = Bus::new(synthetic_bios_with_first_word(0x3528_abcd)).unwrap();
        let mut cpu = Cpu::new();
        cpu.gprs[9] = 0xffff_0000; // $t1 = 0xFFFF0000
        let record = cpu.step_traced(&mut bus).expect("ori decodes");
        assert_eq!(record.gprs[8], 0xffff_abcd);
    }

    #[test]
    fn load_delay_squashed_by_same_reg_addiu() {
        // Regression test for the 12.7M-step parity divergence:
        //   lw    $t1, 0($a0)      # stages load delay
        //   addiu $t1, $zero, 1    # delay slot writes $t1 non-load-wise
        //   nop                    # reveals committed $t1
        // R3000 semantics: addiu's write squashes the load's writeback,
        // so after the three instructions $t1 = 1, not the loaded word.
        let mut bios = vec![0u8; memory::bios::SIZE];
        // lw $t1, 0($a0): opcode=0x23, rs=4 ($a0), rt=9 ($t1), offset=0
        bios[0..4].copy_from_slice(&0x8c89_0000u32.to_le_bytes());
        // addiu $t1, $zero, 1: opcode=0x09, rs=0, rt=9, imm=1
        bios[4..8].copy_from_slice(&0x2409_0001u32.to_le_bytes());
        // nop
        bios[8..12].copy_from_slice(&0u32.to_le_bytes());

        let mut bus = Bus::new(bios).unwrap();
        let mut cpu = Cpu::new();
        // $a0 = 0xBFC0_0000 (some RAM-ish address -- LW reads whatever's
        // there, which for this test is the BIOS itself / zeroes).
        // Actual loaded value doesn't matter; what matters is that
        // ADDIU's write survives.
        cpu.gprs[4] = 0xbfc0_0000;

        cpu.step(&mut bus).expect("lw");
        cpu.step(&mut bus).expect("addiu in delay slot");
        let record = cpu.step_traced(&mut bus).expect("nop reveals state");

        assert_eq!(record.gprs[9], 1, "addiu must survive LW's delay");
    }

    #[test]
    fn addi_traps_on_signed_overflow() {
        // $t0 = 0x7FFFFFFF (i32::MAX). ADDI $t1, $t0, 1 overflows.
        // Post-step: $t1 should be unchanged (not 0x80000000), and
        // CAUSE.ExcCode should read 12 (Overflow).
        let mut bios = vec![0u8; memory::bios::SIZE];
        // lui $t0, 0x7FFF
        bios[0..4].copy_from_slice(&0x3c08_7fffu32.to_le_bytes());
        // ori $t0, $t0, 0xFFFF → $t0 = 0x7FFFFFFF
        bios[4..8].copy_from_slice(&0x3508_ffffu32.to_le_bytes());
        // addi $t1, $t0, 1 → overflow
        bios[8..12].copy_from_slice(&0x2109_0001u32.to_le_bytes());

        let mut bus = Bus::new(bios).unwrap();
        let mut cpu = Cpu::new();
        cpu.step(&mut bus).expect("lui");
        cpu.step(&mut bus).expect("ori");
        let exc_count_before = cpu.exception_counts()[12];
        cpu.step(&mut bus).expect("addi does not bubble an Err");
        assert_eq!(cpu.gprs[9], 0, "t1 must remain unchanged on overflow");
        assert_eq!(
            cpu.exception_counts()[12],
            exc_count_before + 1,
            "Overflow (12) exception must have fired"
        );
        let cause = cpu.cop0[13];
        assert_eq!((cause >> 2) & 0x1f, 12, "CAUSE.ExcCode = 12 after trap");
    }

    #[test]
    fn addi_negative_overflow_traps() {
        // $t0 = 0x80000000 (i32::MIN). ADDI $t1, $t0, -1 overflows.
        let mut bios = vec![0u8; memory::bios::SIZE];
        // lui $t0, 0x8000
        bios[0..4].copy_from_slice(&0x3c08_8000u32.to_le_bytes());
        // addi $t1, $t0, -1 (imm = 0xFFFF)
        bios[4..8].copy_from_slice(&0x2109_ffffu32.to_le_bytes());

        let mut bus = Bus::new(bios).unwrap();
        let mut cpu = Cpu::new();
        cpu.step(&mut bus).expect("lui");
        cpu.step(&mut bus).expect("addi");
        assert_eq!(cpu.gprs[9], 0, "t1 unchanged on negative overflow");
        assert_eq!(cpu.exception_counts()[12], 1);
    }

    #[test]
    fn addi_no_overflow_writes_destination() {
        // Edge: exactly at the boundary (i32::MAX - 1) + 1 = i32::MAX.
        // No overflow; $t1 should receive the result.
        let mut bios = vec![0u8; memory::bios::SIZE];
        // lui $t0, 0x7FFF
        bios[0..4].copy_from_slice(&0x3c08_7fffu32.to_le_bytes());
        // ori $t0, $t0, 0xFFFE → 0x7FFFFFFE
        bios[4..8].copy_from_slice(&0x3508_fffeu32.to_le_bytes());
        // addi $t1, $t0, 1 → 0x7FFFFFFF (no overflow)
        bios[8..12].copy_from_slice(&0x2109_0001u32.to_le_bytes());

        let mut bus = Bus::new(bios).unwrap();
        let mut cpu = Cpu::new();
        cpu.step(&mut bus).expect("lui");
        cpu.step(&mut bus).expect("ori");
        cpu.step(&mut bus).expect("addi");
        assert_eq!(cpu.gprs[9], 0x7fff_ffff);
        assert_eq!(cpu.exception_counts()[12], 0);
    }

    #[test]
    fn add_traps_on_signed_overflow() {
        // $t0 = 0x7FFFFFFF, $t1 = 1. ADD $t2, $t0, $t1 overflows.
        let mut bios = vec![0u8; memory::bios::SIZE];
        // lui $t0, 0x7FFF
        bios[0..4].copy_from_slice(&0x3c08_7fffu32.to_le_bytes());
        // ori $t0, $t0, 0xFFFF
        bios[4..8].copy_from_slice(&0x3508_ffffu32.to_le_bytes());
        // ori $t1, $zero, 1
        bios[8..12].copy_from_slice(&0x3409_0001u32.to_le_bytes());
        // add $t2, $t0, $t1 -- special=0, rs=8, rt=9, rd=10, funct=0x20
        let add = (8u32 << 21) | (9u32 << 16) | (10u32 << 11) | 0x20u32;
        bios[12..16].copy_from_slice(&add.to_le_bytes());

        let mut bus = Bus::new(bios).unwrap();
        let mut cpu = Cpu::new();
        cpu.step(&mut bus).expect("lui");
        cpu.step(&mut bus).expect("ori t0");
        cpu.step(&mut bus).expect("ori t1");
        cpu.step(&mut bus).expect("add");
        assert_eq!(cpu.gprs[10], 0, "t2 unchanged on overflow");
        assert_eq!(cpu.exception_counts()[12], 1);
    }

    #[test]
    fn sub_traps_on_signed_overflow() {
        // $t0 = 0x80000000 (i32::MIN), $t1 = 1. SUB $t2, $t0, $t1 =
        // i32::MIN - 1, which overflows.
        let mut bios = vec![0u8; memory::bios::SIZE];
        // lui $t0, 0x8000
        bios[0..4].copy_from_slice(&0x3c08_8000u32.to_le_bytes());
        // ori $t1, $zero, 1
        bios[4..8].copy_from_slice(&0x3409_0001u32.to_le_bytes());
        // sub $t2, $t0, $t1 -- funct=0x22
        let sub = (8u32 << 21) | (9u32 << 16) | (10u32 << 11) | 0x22u32;
        bios[8..12].copy_from_slice(&sub.to_le_bytes());

        let mut bus = Bus::new(bios).unwrap();
        let mut cpu = Cpu::new();
        cpu.step(&mut bus).expect("lui");
        cpu.step(&mut bus).expect("ori t1");
        cpu.step(&mut bus).expect("sub");
        assert_eq!(cpu.gprs[10], 0, "t2 unchanged on overflow");
        assert_eq!(cpu.exception_counts()[12], 1);
    }

    #[test]
    fn sub_no_overflow_writes_destination() {
        // 10 - 3 = 7 -- ordinary subtract, no trap.
        let mut bios = vec![0u8; memory::bios::SIZE];
        // ori $t0, $zero, 10
        bios[0..4].copy_from_slice(&0x3408_000au32.to_le_bytes());
        // ori $t1, $zero, 3
        bios[4..8].copy_from_slice(&0x3409_0003u32.to_le_bytes());
        // sub $t2, $t0, $t1
        let sub = (8u32 << 21) | (9u32 << 16) | (10u32 << 11) | 0x22u32;
        bios[8..12].copy_from_slice(&sub.to_le_bytes());

        let mut bus = Bus::new(bios).unwrap();
        let mut cpu = Cpu::new();
        cpu.step(&mut bus).expect("ori t0");
        cpu.step(&mut bus).expect("ori t1");
        cpu.step(&mut bus).expect("sub");
        assert_eq!(cpu.gprs[10], 7);
        assert_eq!(cpu.exception_counts()[12], 0);
    }

    #[test]
    fn should_take_interrupt_skips_gte_cofun_next() {
        // Arrange a bus where IRQ is pending + enabled, and the next
        // instruction at PC is a GTE cofun (top byte 0x4A). The
        // hardware-bug workaround says: don't fire the IRQ.
        let mut bus = Bus::new(synthetic_bios_with_first_word(0x4a00_0001)).unwrap();
        let mut cpu = Cpu::new();
        // Set SR IEc (bit 0) + IM2 (bit 10) so IRQ is unmasked.
        cpu.cop0[12] = 0x401;
        // Raise a hardware IRQ and set the mask so it's pending.
        bus.irq_mut().raise(crate::irq::IrqSource::VBlank);
        bus.irq_mut().write_mask(0x1);
        // PC points at the cofun at the BIOS reset vector.
        assert_eq!(cpu.pc(), 0xbfc0_0000);
        // With a GTE cofun at PC, the workaround should refuse to fire.
        assert!(!cpu.should_take_interrupt(&mut bus));
        // Now change the word to something non-cofun -- same opcode
        // area but bit 25 clear (MFC2): top byte becomes 0x48 which
        // doesn't match the mask. The IRQ should fire.
        bus = Bus::new(synthetic_bios_with_first_word(0x4800_0000)).unwrap();
        bus.irq_mut().raise(crate::irq::IrqSource::VBlank);
        bus.irq_mut().write_mask(0x1);
        assert!(cpu.should_take_interrupt(&mut bus));
    }

    /// A GTE command at `0x8000_1004` behind a nop, interrupts enabled,
    /// vector in RAM. Returns the CPU after `before_gte` has run on it.
    fn gte_irq_fixture(before_gte: impl FnOnce(&mut Bus)) -> (Cpu, Bus) {
        let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
        bus.write32(0x8000_1000, 0); // nop
        bus.write32(0x8000_1004, 0x4a18_0001); // RTPS
        bus.write32(0x8000_1008, 0);
        let mut cpu = Cpu::new();
        cpu.pc = 0x8000_1000;
        cpu.cop0[12] = 0x4000_0401; // CU2, IM2, IEc; BEV clear
        bus.irq_mut().write_mask(0x1);
        // SXY FIFO sentinels: each RTPS shifts SXY1 into SXY0.
        cpu.cop2.write_data(12, 0x5a5a_0001);
        cpu.cop2.write_data(13, 0x5a5a_0002);
        cpu.cop2.write_data(14, 0x5a5a_0003);
        cpu.step(&mut bus).unwrap(); // the nop, which arms the watch
        before_gte(&mut bus);
        cpu.step(&mut bus).unwrap(); // the RTPS
        (cpu, bus)
    }

    #[test]
    fn interrupt_raised_before_a_gte_command_is_taken_after_it_with_epc_on_it() {
        let (cpu, _) = gte_irq_fixture(|bus| bus.irq_mut().raise(crate::irq::IrqSource::VBlank));
        assert_eq!(cpu.cop0[14], 0x8000_1004, "EPC stays on the GTE command");
        assert_eq!(cpu.pc(), 0x8000_0080);
        assert_eq!(cpu.cop2.read_data(12), 0x5a5a_0002, "the command ran once");
    }

    #[test]
    fn gte_command_without_a_new_interrupt_runs_normally() {
        let (cpu, _) = gte_irq_fixture(|_| {});
        assert_eq!(cpu.pc(), 0x8000_1008);
        assert_eq!(cpu.cop2.read_data(12), 0x5a5a_0002);
    }

    /// Run `code` from `0x8000_1000` for `steps` instructions with `$t0`
    /// = 0x7FFF_FFFF and `$t1` = 1; returns (Cause, EPC).
    fn fault_fixture(code: &[u32], steps: usize) -> (u32, u32) {
        let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
        for (i, word) in code.iter().enumerate() {
            bus.write32(0x8000_1000 + 4 * i as u32, *word);
        }
        let mut cpu = Cpu::new();
        cpu.pc = 0x8000_1000;
        cpu.cop0[12] = 0;
        cpu.set_gpr(8, 0x7fff_ffff);
        cpu.set_gpr(9, 1);
        for _ in 0..steps {
            cpu.step(&mut bus).unwrap();
        }
        assert_eq!(cpu.pc(), 0x8000_0080, "the fault was taken");
        (cpu.cop0[13], cpu.cop0[14])
    }

    const ADD_OVERFLOW: u32 = 0x0109_5020; // add $t2, $t0, $t1
    const BD: u32 = 1 << 31;

    #[test]
    fn overflow_outside_a_delay_slot_reports_its_own_address() {
        let (cause, epc) = fault_fixture(&[ADD_OVERFLOW], 1);
        assert_eq!((cause >> 2) & 0x1f, 12);
        assert_eq!(cause & BD, 0);
        assert_eq!(epc, 0x8000_1000);
    }

    #[test]
    fn overflow_in_a_not_taken_branch_delay_slot_reports_the_branch() {
        // bne $zero, $zero (never taken); add in its delay slot.
        let (cause, epc) = fault_fixture(&[0x1400_0004, ADD_OVERFLOW], 2);
        assert_eq!((cause >> 2) & 0x1f, 12);
        assert_ne!(cause & BD, 0);
        assert_eq!(epc, 0x8000_1000);
    }

    #[test]
    fn load_address_error_in_a_taken_branch_delay_slot_reports_the_branch() {
        // beq $zero, $zero (always taken); lw $t2, 1($zero) in its slot.
        let (cause, epc) = fault_fixture(&[0x1000_0004, 0x8c0a_0001], 2);
        assert_eq!((cause >> 2) & 0x1f, 4);
        assert_ne!(cause & BD, 0);
        assert_eq!(epc, 0x8000_1000);
    }

    /// Truth-table regression for LWL / LWR / SWL / SWR unaligned
    /// ops against the lane tables of the MIPS architecture (PSX-SPX). LWL was
    /// previously inverted (shift = (addr & 3) * 8 instead of
    /// (3 - (addr & 3)) * 8), which corrupted every unaligned
    /// word load -- the root cause of an observed commercial stack
    /// corruption after the Sony logo, where the game iterates
    /// strings via lwl/lwr pairs, and one of those overwrote the
    /// saved $ra.
    #[test]
    fn lwl_truth_table() {
        // The architecture's lane tables:
        //   LWL_MASK  = {0x00FFFFFF, 0x0000FFFF, 0x000000FF, 0x00000000}
        //   LWL_SHIFT = {24, 16, 8, 0}
        // Result formula: rt = (rt & mask) | (mem << shift)
        // For Mem = 0x12345678 (bytes 78 56 34 12 in LE memory),
        // Reg = 0xAABBCCDD:
        //   addr&3=0 → (rt & 0x00FFFFFF) | (mem << 24) = 0x78BBCCDD
        //   addr&3=1 → (rt & 0x0000FFFF) | (mem << 16) = 0x5678CCDD
        //   addr&3=2 → (rt & 0x000000FF) | (mem << 8)  = 0x345678DD
        //   addr&3=3 → (rt & 0x00000000) | (mem << 0)  = 0x12345678
        let mem = 0x1234_5678u32;
        let reg = 0xaabb_ccddu32;
        let expected = [0x78bb_ccddu32, 0x5678_ccdd, 0x3456_78dd, 0x1234_5678];
        for aw in 0..=3u32 {
            let shift = (3 - (aw & 3)) * 8;
            let mask = !(0xffff_ffffu32 << shift);
            let result = (reg & mask) | (mem << shift);
            assert_eq!(
                result, expected[aw as usize],
                "LWL addr&3={aw}: got 0x{result:08x}, want 0x{:08x}",
                expected[aw as usize]
            );
        }
    }

    #[test]
    fn lwr_truth_table() {
        // LWR_MASK  = {0x00000000, 0xFF000000, 0xFFFF0000, 0xFFFFFF00}
        // LWR_SHIFT = {0, 8, 16, 24}
        // For Mem = 0x12345678, Reg = 0xAABBCCDD:
        //   addr&3=0 → 0x12345678
        //   addr&3=1 → 0xAA123456
        //   addr&3=2 → 0xAABB1234
        //   addr&3=3 → 0xAABBCC12
        let mem = 0x1234_5678u32;
        let reg = 0xaabb_ccddu32;
        let expected = [0x1234_5678u32, 0xaa12_3456, 0xaabb_1234, 0xaabb_cc12];
        for aw in 0..=3u32 {
            let shift = (aw & 3) * 8;
            let mask = !(0xffff_ffffu32 >> shift);
            let result = (reg & mask) | (mem >> shift);
            assert_eq!(
                result, expected[aw as usize],
                "LWR addr&3={aw}: got 0x{result:08x}, want 0x{:08x}",
                expected[aw as usize]
            );
        }
    }

    #[test]
    fn partial_word_bus_reads_select_lanes_and_charge_lane_steering() {
        let cpu = Cpu::new();
        let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
        bus.write32(0x1000, 0x1234_5678);

        // Keep this lane-steering test away from the DRAM refresh slot at
        // cycle zero. Refresh contention has its own bus-timing coverage.
        let settle = (100 - bus.cycles()) as u32;
        bus.add_cycles(settle);

        // Main RAM selects lanes for nothing: every form is the six RAM
        // stalls. hwtest v1.22 record 0xCC reads 901 clocks for 64 lwl/lwr
        // pairs on silicon, two plain loads each. The steering cycles belong
        // to the 16-bit SPU bus they were fitted on.
        let start = bus.cycles();
        assert_eq!(cpu.read_lwl_lanes(0x1001, &mut bus), 0x0000_5678);
        assert_eq!(bus.cycles() - start, 6);

        let start = bus.cycles();
        assert_eq!(cpu.read_lwr_lanes(0x1002, &mut bus), 0x1234_0000);
        assert_eq!(bus.cycles() - start, 6);

        let start = bus.cycles();
        assert_eq!(cpu.read_lwl_lanes(0x1003, &mut bus), 0x1234_5678);
        assert_eq!(bus.cycles() - start, 6);

        assert_eq!(Cpu::unaligned_lane_cycles(0x1f80_1daa, 2), 2);
        assert_eq!(Cpu::unaligned_lane_cycles(0x8000_1000, 2), 0);
        assert_eq!(Cpu::unaligned_lane_cycles(0x1f80_0000, 2), 0);
    }

    /// Cycles for `program` run warm from KSEG0, the way the hwtest warm
    /// harness runs a block: once to fill the I-cache, then timed.
    fn warm_cycles(cpu: &mut Cpu, bus: &mut Bus, program: &[u32]) -> u64 {
        const BASE: u32 = 0x8000_1000;
        cpu.cache_control = CACHE_CONTROL_BIOS_NORMAL;
        for (index, word) in program.iter().enumerate() {
            bus.write32(BASE + index as u32 * 4, *word);
        }
        let mut elapsed = 0;
        for _pass in 0..2 {
            // Clear of the DRAM refresh slot, which has its own coverage.
            let settle = 600 - (bus.cycles() % 515);
            bus.add_cycles(settle as u32 % 515);
            cpu.pc = BASE;
            let start = bus.cycles();
            for _ in program {
                cpu.step(bus).unwrap();
            }
            elapsed = bus.cycles() - start;
        }
        elapsed
    }

    const MULTU_T0_T1: u32 = (8 << 21) | (9 << 16) | 0x19;
    const MFLO_T2: u32 = (10 << 11) | 0x12;

    fn multu_gap_program(gap: usize) -> [u32; 18] {
        let mut program = [0u32; 18];
        program[0] = MULTU_T0_T1;
        program[1 + gap] = MFLO_T2;
        program
    }

    fn limit_oracles(mask: u32, free: &str, wait: &str) -> crate::limits::LimitOracles {
        use crate::limits::{LimitOracles, RangeSet};
        LimitOracles::new(
            mask,
            0,
            RangeSet::parse(free).unwrap(),
            RangeSet::parse(wait).unwrap(),
            RangeSet::default(),
        )
    }

    /// `warm_cycles` on a fresh machine, with `limits` installed.
    fn warm_cycles_with(limits: crate::limits::LimitOracles, program: &[u32]) -> u64 {
        let mut cpu = Cpu::new();
        let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
        bus.set_limit_oracles(limits);
        cpu.gprs[8] = 0x8000_4000;
        cpu.gprs[9] = 0x0001_0041;
        cpu.cop0[12] |= 1 << 30; // COP2 usable
        warm_cycles(&mut cpu, &mut bus, program)
    }

    #[test]
    fn muldiv_oracle_removes_the_hilo_interlock() {
        use crate::limits::MULDIV;
        let program = multu_gap_program(0);
        // rs = 0x8000_4000: the full 13-cycle multiply.
        assert_eq!(
            warm_cycles_with(limit_oracles(0, "", ""), &program[..2]),
            15
        );
        assert_eq!(
            warm_cycles_with(limit_oracles(MULDIV, "", ""), &program[..2]),
            2
        );
    }

    #[test]
    fn gte_oracle_removes_the_command_interlock() {
        use crate::limits::GTE;
        const RTPS: u32 = 0x4a08_0001;
        const MFC2_T2_SXY2: u32 = 0x480a_7000;
        let mut program = std::vec![RTPS, MFC2_T2_SXY2];
        program.extend(std::iter::repeat_n(0, 20));
        assert_eq!(warm_cycles_with(limit_oracles(0, "", ""), &program), 37);
        assert_eq!(warm_cycles_with(limit_oracles(GTE, "", ""), &program), 22);
    }

    #[test]
    fn swc2_waits_for_a_running_command_like_mfc2() {
        // psx-spx lists SWC2 with MFC2 and CFC2 as the GTE reads that wait
        // for the command in flight; hwtest records 0x130-0x134 measure the
        // MFC2 wait (37 clocks a turn against 22 with the read after the
        // command has finished, `gte_oracle_removes_the_command_interlock`).
        // SWC2 of SXY2 (data register 14) to RAM must show the same wait.
        const RTPS: u32 = 0x4a08_0001;
        const MFC2_T2_SXY2: u32 = 0x480a_7000;
        const SWC2_SXY2: u32 = (0x3a << 26) | (8 << 21) | (14 << 16);
        let turn = |read: u32, gap: usize| {
            let mut program = std::vec![RTPS, read];
            program.extend(std::iter::repeat_n(0, gap));
            warm_cycles_with(limit_oracles(0, "", ""), &program)
        };
        assert_eq!(turn(MFC2_T2_SXY2, 20), 37);
        assert_eq!(turn(SWC2_SXY2, 20), turn(MFC2_T2_SXY2, 20));
        // With the command long finished the read costs no wait.
        let settled = |read: u32| {
            let mut program = std::vec![RTPS];
            program.extend(std::iter::repeat_n(0, 20));
            program.push(read);
            warm_cycles_with(limit_oracles(0, "", ""), &program)
        };
        assert_eq!(settled(SWC2_SXY2), settled(MFC2_T2_SXY2));
    }

    #[test]
    fn ram_oracle_makes_loads_and_stores_cost_their_issue_cycle() {
        use crate::limits::RAM;
        let loads = [LW_T1_T0; 8];
        let stores = [SW_ZERO_T0; 8];
        assert_eq!(warm_cycles_with(limit_oracles(0, "", ""), &loads), 56);
        assert_eq!(warm_cycles_with(limit_oracles(RAM, "", ""), &loads), 8);
        assert_eq!(warm_cycles_with(limit_oracles(0, "", ""), &stores), 12);
        assert_eq!(warm_cycles_with(limit_oracles(RAM, "", ""), &stores), 8);
    }

    #[test]
    fn mmio_oracle_makes_status_polls_cost_one_cycle() {
        use crate::limits::MMIO;
        let lw_gpustat = (0x23 << 26) | (8 << 21) | (9 << 16);
        let run = |mask| {
            let mut cpu = Cpu::new();
            let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
            bus.set_limit_oracles(limit_oracles(mask, "", ""));
            let program = [lw_gpustat; 4];
            cpu.gprs[8] = 0x1f80_1814;
            warm_cycles(&mut cpu, &mut bus, &program)
        };
        assert!(run(0) > 4);
        assert_eq!(run(MMIO), 4);
    }

    #[test]
    fn icache_oracle_makes_a_cold_run_cost_its_issue_cycles() {
        use crate::limits::ICACHE;
        let cold = |mask| {
            let mut cpu = Cpu::new();
            let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
            bus.set_limit_oracles(limit_oracles(mask, "", ""));
            cpu.cache_control = CACHE_CONTROL_BIOS_NORMAL;
            for index in 0..8u32 {
                bus.write32(0x8000_1000 + index * 4, ADDIU_T2);
            }
            bus.add_cycles(100);
            cpu.pc = 0x8000_1000;
            let start = bus.cycles();
            for _ in 0..8 {
                cpu.step(&mut bus).unwrap();
            }
            bus.cycles() - start
        };
        assert!(cold(0) > 8);
        assert_eq!(cold(ICACHE), 8);
    }

    #[test]
    fn free_ranges_take_no_time_and_wait_ranges_are_counted() {
        let program = [ADDIU_T2; 8];
        // The program sits at 0x80001000; free its first four words.
        let mut cpu = Cpu::new();
        let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
        bus.set_limit_oracles(limit_oracles(
            0,
            "80001000 80001010 f",
            "80001010 80001020 w",
        ));
        let total = warm_cycles(&mut cpu, &mut bus, &program);
        assert_eq!(total, 4);
        // Both passes: the cold one pays refills inside the wait range too.
        let waited = bus.limits.wait_cycles;
        assert!(waited > 8, "{waited}");
        assert!(bus.limits.skipped_cycles >= 8);
        assert_eq!(bus.limits.free_instructions, 8);
        assert_eq!(bus.limits.thawed_accesses, 0);
        assert_eq!(bus.limits.wait_stalls, [0; 6]); // no cycle profile, no split
                                                    // Counting alone changes nothing.
        let counted = warm_cycles_with(limit_oracles(0, "", "80001000 80001020 w"), &program);
        assert_eq!(
            counted,
            warm_cycles_with(limit_oracles(0, "", ""), &program)
        );
    }

    #[test]
    fn a_free_range_still_pays_for_hardware_reads() {
        // Four GPUSTAT reads in a free range: the issue cycles are free, the
        // MMIO wait states are not.
        let lw_gpustat = (0x23 << 26) | (8 << 21) | (9 << 16);
        let run = |free: &str| {
            let mut cpu = Cpu::new();
            let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
            bus.set_limit_oracles(limit_oracles(0, free, ""));
            cpu.gprs[8] = 0x1f80_1814;
            let cycles = warm_cycles(&mut cpu, &mut bus, &[lw_gpustat; 4]);
            (cycles, bus.limits.thawed_accesses)
        };
        let (plain, _) = run("");
        let (free, thawed) = run("80001000 80001010 f");
        assert_eq!(thawed, 8);
        assert_eq!(free, plain - 4);
    }

    #[test]
    fn wait_ranges_split_their_stalls_when_the_cycle_profile_is_on() {
        let mut cpu = Cpu::new();
        let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
        bus.set_limit_oracles(limit_oracles(0, "", "80001000 80001020 w"));
        cpu.set_cpu_cycle_profile_enabled(true);
        cpu.gprs[8] = 0x8000_4000;
        warm_cycles(&mut cpu, &mut bus, &[LW_T1_T0; 8]);
        let [_, ram_load, ram_store, mmio, gte, muldiv] = bus.limits.wait_stalls;
        assert!(ram_load > 0);
        assert_eq!((ram_store, mmio, gte, muldiv), (0, 0, 0, 0));
        assert_eq!(
            bus.limits.wait_stalls.iter().sum::<u64>() + cpu.cpu_cycle_profile().issue_cycles,
            bus.limits.wait_cycles
        );
    }

    #[test]
    fn a_multiply_read_one_cycle_early_does_not_stall() {
        // hwtest v1.22 gap sweep on a launch PAL console, per repeat of
        // `multu; k nops; mflo` with a small rs (latency 6): 8 clocks at
        // k = 0, 7 at k = 5, 8 at k = 6, 9 at k = 7.
        for (gap, clocks) in [(0usize, 8u64), (5, 7), (6, 8), (7, 9)] {
            let mut cpu = Cpu::new();
            let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
            cpu.gprs[8] = 0x7ff;
            cpu.gprs[9] = 0x0001_0041;
            let program = multu_gap_program(gap);
            let total = warm_cycles(&mut cpu, &mut bus, &program[..gap + 2]);
            assert_eq!(total, clocks, "gap {gap}");
        }
    }

    #[test]
    fn unaligned_ram_stores_cost_two_ordinary_stores() {
        // hwtest v1.22 record 0xCD: 64 `swl; swr` pairs in 266 clocks.
        let mut cpu = Cpu::new();
        let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
        cpu.gprs[8] = 0x8000_2001;
        let swl = (0x2a << 26) | (8 << 21) | (9 << 16) | 3;
        let swr = (0x2e << 26) | (8 << 21) | (9 << 16);
        let pair = warm_cycles(&mut cpu, &mut bus, &[swl, swr]);
        let sw = (0x2b << 26) | (8 << 21) | (9 << 16) | 3;
        let mut cpu = Cpu::new();
        let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
        cpu.gprs[8] = 0x8000_2001;
        let plain = warm_cycles(&mut cpu, &mut bus, &[sw, sw]);
        assert_eq!(pair, plain);
    }

    const ADDIU_T2: u32 = (0x09 << 26) | (10 << 21) | (10 << 16) | 1;
    const SW_ZERO_T0: u32 = (0x2b << 26) | (8 << 21);
    const LW_T1_T0: u32 = (0x23 << 26) | (8 << 21) | (9 << 16);

    /// `turns` x (`access`, then `behind` independent instructions), warm.
    fn access_then(access: u32, behind: usize, turns: usize) -> u64 {
        let mut program = std::vec::Vec::new();
        for _ in 0..turns {
            program.push(access);
            program.extend(std::iter::repeat_n(ADDIU_T2, behind));
        }
        let mut cpu = Cpu::new();
        let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
        cpu.gprs[8] = 0x8000_4000;
        warm_cycles(&mut cpu, &mut bus, &program)
    }

    #[test]
    fn the_write_buffer_hides_a_store_with_work_behind_it() {
        // hwtest v1.23 0x129/0x12A, v1.22 0x1F/0x76: clocks a turn.
        assert_eq!(access_then(SW_ZERO_T0, 1, 16), 16 * 2);
        assert_eq!(access_then(SW_ZERO_T0, 2, 16), 16 * 3);
        assert_eq!(access_then(SW_ZERO_T0, 3, 16), 16 * 4);
        // Back to back: four slots, then one store per completed write.
        // 0x12D has a burst of eight at twelve clocks.
        assert_eq!(access_then(SW_ZERO_T0, 0, 8), 12);
        assert_eq!(access_then(SW_ZERO_T0, 0, 4), 4);
    }

    #[test]
    fn a_ram_load_hides_the_third_to_sixth_instruction_behind_it() {
        // hwtest v1.22/v1.23 0xC8, 0x74, 0x125-0x128, 0xCE: clocks a turn.
        for (behind, clocks) in [
            (0u64, 7u64),
            (1, 8),
            (2, 9),
            (3, 9),
            (4, 9),
            (6, 9),
            (8, 11),
        ] {
            let turns = 8;
            let total = access_then(LW_T1_T0, behind as usize, turns);
            assert_eq!(total, clocks * turns as u64, "{behind} behind");
        }
    }

    #[test]
    fn an_instruction_that_reads_the_loaded_register_is_not_hidden() {
        // `lw t1; addiu x3; addu t3,t1,t1` : the fourth instruction would hide,
        // but it needs the value.
        let addu_t3_t1_t1 = (9 << 21) | (9 << 16) | (11 << 11) | 0x21;
        let dependent = [LW_T1_T0, ADDIU_T2, ADDIU_T2, addu_t3_t1_t1, ADDIU_T2];
        let independent = [LW_T1_T0, ADDIU_T2, ADDIU_T2, ADDIU_T2, ADDIU_T2];
        // A fresh machine each: the I-cache would keep serving the first
        // program to the second.
        let run = |program: &[u32]| {
            let mut cpu = Cpu::new();
            let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
            cpu.gprs[8] = 0x8000_4000;
            warm_cycles(&mut cpu, &mut bus, program)
        };
        let with_use = run(&dependent);
        let without = run(&independent);
        assert_eq!(without, 9);
        assert_eq!(with_use, 11);
    }

    #[test]
    fn a_coprocessor_read_waits_for_the_running_command() {
        // hwtest v1.23 0x130-0x134: RTPS; mfc2; 20 nops is 37 clocks a turn,
        // and 22 (plus the 16 nops) when the read comes after RTPS is done.
        const RTPS: u32 = 0x4a08_0001;
        const MFC2_T2_SXY2: u32 = 0x480a_7000;
        let turn = |nops_before: usize| {
            let mut program = std::vec![RTPS];
            program.extend(std::iter::repeat_n(0, nops_before));
            program.push(MFC2_T2_SXY2);
            program.extend(std::iter::repeat_n(0, 20));
            let mut cpu = Cpu::new();
            let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
            cpu.cop0[12] |= 1 << 30; // COP2 usable
            warm_cycles(&mut cpu, &mut bus, &program)
        };
        assert_eq!(turn(0), 37);
        assert_eq!(turn(16), 22 + 16);
    }

    #[test]
    fn a_load_waits_for_a_streaming_line_fill_and_pays_ram_size_bit_7() {
        // hwtest v1.22 records 0x3C/0x3D: a cold sweep of `lw; nop; lw; nop`
        // lines costs 24 clocks a line with RAM_SIZE bit 7 set and 23 clear
        // (6242 and 5958 for 256 lines, less the refresh slots).
        for (ram_size, clocks) in [(0x0000_0b88u32, 24u64), (0x0000_0b08, 23)] {
            let mut cpu = Cpu::new();
            let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
            bus.write32(0x1f80_1060, ram_size);
            cpu.cache_control = CACHE_CONTROL_BIOS_NORMAL;
            cpu.gprs[25] = 0x8000_4000;
            let lw = (0x23 << 26) | (25 << 21) | (3 << 16);
            for (index, word) in [lw, 0, lw, 0].into_iter().enumerate() {
                bus.write32(0x8000_1000 + index as u32 * 4, word);
            }
            bus.add_cycles(100);
            cpu.pc = 0x8000_1000;
            let start = bus.cycles();
            for _ in 0..4 {
                cpu.step(&mut bus).unwrap();
            }
            assert_eq!(bus.cycles() - start, clocks, "RAM_SIZE {ram_size:#x}");
        }
    }

    /// Clocks a turn of `lw $8, imm($3); <second>; bne $9, $0, top; nop` takes
    /// once the loop is warm, with `$3` = 0x1F800000.
    fn warm_turn_of_a_register_poll(imm: u32, second: u32) -> u64 {
        let mut cpu = Cpu::new();
        let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
        cpu.cache_control = CACHE_CONTROL_BIOS_NORMAL;
        cpu.gprs[3] = 0x1f80_0000;
        let lw = (0x23 << 26) | (3 << 21) | (8 << 16) | imm;
        let bne = (0x05 << 26) | (9 << 21) | 0xfffd;
        for (index, word) in [lw, second, bne, 0].into_iter().enumerate() {
            bus.write32(0x8000_1000 + index as u32 * 4, word);
        }
        bus.add_cycles(100);
        cpu.pc = 0x8000_1000;
        cpu.gprs[9] = 1;
        for _ in 0..8 {
            cpu.step(&mut bus).unwrap();
        }
        let start = bus.cycles();
        for _ in 0..4 {
            cpu.step(&mut bus).unwrap();
        }
        bus.cycles() - start
    }

    #[test]
    fn the_wait_of_an_on_die_register_read_overlaps_the_instructions_behind_it() {
        // hwtest v2.2, the SDK's spin loop (`lw` of SIO0 STAT, `addiu`, `bne`,
        // `nop`): records 0xD1 to 0xDB grow 6.85 clocks a spin, where the `lw`
        // alone costs 5 (record 0x4F) and the three others 3 more. The wait
        // of the read hides the last of them, as a RAM load's does.
        let addiu = (0x09 << 26) | (9 << 21) | (10 << 16); // addiu $10, $9, 0
        assert_eq!(warm_turn_of_a_register_poll(0x1044, addiu), 7);
        // An instruction that needs the loaded value ends the shadow.
        let uses = 0x25 | (8 << 21) | (10 << 11); // or $10, $8, $0: funct 0x25 reads $8
        assert_eq!(warm_turn_of_a_register_poll(0x1044, uses), 8);
        // The CD-ROM and SPU buses are not on die: their reads hide nothing.
        for imm in [0x1800, 0x1c00] {
            assert_eq!(
                warm_turn_of_a_register_poll(imm, addiu),
                warm_turn_of_a_register_poll(imm, uses),
                "{imm:#x}"
            );
        }
    }

    #[test]
    fn cache_control_nostr_makes_a_line_fill_blocking() {
        // hwtest v1.22 records 0xE1/0xE9: a cold sweep of nops costs 9 clocks
        // a line streaming and 13 with NOSTR set.
        for (cache_control, clocks) in [
            (CACHE_CONTROL_BIOS_NORMAL, 9u64),
            (CACHE_CONTROL_BIOS_NORMAL | CACHE_CONTROL_NOSTR, 13),
        ] {
            let mut cpu = Cpu::new();
            let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
            cpu.cache_control = cache_control;
            bus.add_cycles(100);
            cpu.pc = 0x8000_1000;
            let start = bus.cycles();
            for _ in 0..4 {
                cpu.step(&mut bus).unwrap();
            }
            assert_eq!(bus.cycles() - start, clocks);
        }
    }

    #[test]
    fn jumping_out_of_a_streaming_fill_waits_for_it_and_restarts() {
        // A cold `j; nop` leaf against the same leaf warm, entered at word 0,
        // 1 and 2 of its line. Silicon, both consoles: 8, 7 and 5 clocks
        // (records 0x42-0x44 read 26/25/23 against 0x45's 18), and 8.2 a call
        // in the alias ping-pong (0x8C/0x8D).
        let j_far = (0x02 << 26) | ((0x8000_3040u32 & 0x0fff_ffff) >> 2);
        for (entry_word, extra) in [(0u32, 8u64), (1, 7), (2, 5)] {
            let mut cpu = Cpu::new();
            let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
            cpu.cache_control = CACHE_CONTROL_BIOS_NORMAL;
            let leaf = 0x8000_1000 + entry_word * 4;
            bus.write32(leaf, j_far);
            // Make the landing line resident, so only the leaf's line can
            // miss. (0x3040, not 0x3000: that shares the leaf's cache index.)
            cpu.pc = 0x8000_3040;
            for _ in 0..4 {
                cpu.step(&mut bus).unwrap();
            }
            let mut clocks = [0u64; 2];
            for pass in &mut clocks {
                bus.add_cycles(100);
                cpu.pc = leaf;
                let start = bus.cycles();
                for _ in 0..3 {
                    cpu.step(&mut bus).unwrap();
                }
                *pass = bus.cycles() - start;
            }
            assert_eq!(clocks[1], 3, "entry word {entry_word}");
            assert_eq!(clocks[0] - clocks[1], extra, "entry word {entry_word}");
        }
    }

    #[test]
    fn a_multiply_does_not_hide_behind_a_front_loaded_refill() {
        // `multu` as the last word of a line, `mflo` as the first of the next,
        // cold. The missed word lands two clocks after the miss, so the read
        // is three clocks behind the multiply and still stalls: 1 + 2 + 1 + 4
        // for a latency of 6. Charging the whole fill before the first word
        // would have hidden the multiply inside it.
        let mut cpu = Cpu::new();
        let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
        cpu.cache_control = CACHE_CONTROL_BIOS_NORMAL;
        cpu.gprs[8] = 0x7ff;
        cpu.gprs[9] = 0x0001_0041;
        bus.write32(0x8000_100c, MULTU_T0_T1);
        bus.write32(0x8000_1010, MFLO_T2);
        cpu.pc = 0x8000_1000;
        for _ in 0..3 {
            cpu.step(&mut bus).unwrap();
        }
        bus.add_cycles(100);
        let start = bus.cycles();
        cpu.step(&mut bus).unwrap();
        cpu.step(&mut bus).unwrap();
        assert_eq!(bus.cycles() - start, 8);
    }

    #[test]
    fn code_run_through_kseg1_costs_six_clocks_an_instruction() {
        // hwtest v1.22 record 0x1E: 128 nops through KSEG1 in 784 clocks.
        let mut cpu = Cpu::new();
        let mut bus = Bus::new(synthetic_bios_with_first_word(0)).unwrap();
        cpu.cache_control = CACHE_CONTROL_BIOS_NORMAL;
        bus.add_cycles(100);
        cpu.pc = 0xa000_1000;
        let start = bus.cycles();
        for _ in 0..8 {
            cpu.step(&mut bus).unwrap();
        }
        assert_eq!(bus.cycles() - start, 48);
    }

    #[test]
    fn swl_truth_table() {
        // SWL_MASK  = {0xFFFFFF00, 0xFFFF0000, 0xFF000000, 0x00000000}
        // SWL_SHIFT = {24, 16, 8, 0}  (applied as reg >> shift)
        // For Mem = 0xAABBCCDD, Reg = 0x12345678:
        //   addr&3=0 → (AABBCCDD & FFFFFF00) | (12345678 >> 24) = 0xAABBCC12
        //   addr&3=1 → (AABBCCDD & FFFF0000) | (12345678 >> 16) = 0xAABB1234
        //   addr&3=2 → (AABBCCDD & FF000000) | (12345678 >> 8)  = 0xAA123456
        //   addr&3=3 → 0x12345678
        let mem = 0xaabb_ccddu32;
        let reg = 0x1234_5678u32;
        let expected = [0xaabb_cc12u32, 0xaabb_1234, 0xaa12_3456, 0x1234_5678];
        for aw in 0..=3u32 {
            let shift = (aw & 3) * 8;
            let mask = !(0xffff_ffffu32 >> (24 - shift));
            let result = (mem & mask) | (reg >> (24 - shift));
            assert_eq!(
                result, expected[aw as usize],
                "SWL addr&3={aw}: got 0x{result:08x}, want 0x{:08x}",
                expected[aw as usize]
            );
        }
    }

    #[test]
    fn swr_truth_table() {
        // SWR_MASK  = {0x00000000, 0x000000FF, 0x0000FFFF, 0x00FFFFFF}
        // SWR_SHIFT = {0, 8, 16, 24}  (applied as reg << shift)
        // For Mem = 0xAABBCCDD, Reg = 0x12345678:
        //   addr&3=0 → 0x12345678
        //   addr&3=1 → 0x345678DD
        //   addr&3=2 → 0x5678CCDD
        //   addr&3=3 → 0x78BBCCDD
        let mem = 0xaabb_ccddu32;
        let reg = 0x1234_5678u32;
        let expected = [0x1234_5678u32, 0x3456_78dd, 0x5678_ccdd, 0x78bb_ccdd];
        for aw in 0..=3u32 {
            let shift = (aw & 3) * 8;
            let mask = !(0xffff_ffffu32 << shift);
            let result = (mem & mask) | (reg << shift);
            assert_eq!(
                result, expected[aw as usize],
                "SWR addr&3={aw}: got 0x{result:08x}, want 0x{:08x}",
                expected[aw as usize]
            );
        }
    }

    /// Step a single load/store at the BIOS reset vector with `$a0`
    /// (rs=4) preset to `base`. Returns the post-step CPU + bus so
    /// callers can inspect COP0 and cycle counters. The opcode word
    /// must use rs=4 so this preset is the effective base register.
    fn step_one_load_store(opword: u32, base: u32) -> (Cpu, Bus) {
        let mut bus = Bus::new(synthetic_bios_with_first_word(opword)).unwrap();
        let mut cpu = Cpu::new();
        cpu.gprs[4] = base;
        cpu.step(&mut bus).expect("op decodes");
        (cpu, bus)
    }

    fn assert_address_error(cpu: &Cpu, expected_code: u32, expected_bad: u32, lw_pc: u32) {
        // CAUSE.ExcCode lives in bits 6..2.
        let exc_code = (cpu.cop0[13] >> 2) & 0x1f;
        assert_eq!(exc_code, expected_code, "ExcCode mismatch");
        assert_eq!(cpu.cop0[8], expected_bad, "BadVaddr mismatch");
        assert_eq!(cpu.cop0[14], lw_pc, "EPC mismatch");
        // SR.BEV is 0 at reset (Cpu::new), so traps fired before SR gets
        // explicitly configured land on the non-BEV vector.
        assert_eq!(cpu.pc(), 0x8000_0080, "vector mismatch");
    }

    #[test]
    fn op_lw_misaligned_addr_raises_adel() {
        // LW $t1, 1($a0); base aligned so the +1 offset is what
        // lands the address on a non-word boundary.
        let (cpu, _bus) = step_one_load_store(0x8c89_0001, 0xbfc0_0000);
        assert_address_error(&cpu, 4, 0xbfc0_0001, 0xbfc0_0000);
        // No load delay should have been queued -- the trap fires
        // before the bus access. After one extra step the destination
        // register must still be untouched.
        assert_eq!(cpu.gprs[9], 0, "rt must remain unchanged on AdEL");
    }

    #[test]
    fn op_lh_misaligned_addr_raises_adel() {
        // LH $t1, 1($a0): odd halfword address.
        let (cpu, _bus) = step_one_load_store(0x8489_0001, 0xbfc0_0000);
        assert_address_error(&cpu, 4, 0xbfc0_0001, 0xbfc0_0000);
    }

    #[test]
    fn op_lhu_misaligned_addr_raises_adel() {
        // LHU $t1, 1($a0): odd halfword address.
        let (cpu, _bus) = step_one_load_store(0x9489_0001, 0xbfc0_0000);
        assert_address_error(&cpu, 4, 0xbfc0_0001, 0xbfc0_0000);
    }

    #[test]
    fn op_sw_misaligned_addr_raises_ades() {
        // SW $t1, 1($a0): word write to odd address. Use scratch RAM
        // (0x0000_0000 .. 2 MiB) as the base so a non-trapping SW
        // would actually land somewhere -- proves the trap fired
        // before the bus write rather than just being silently no-op.
        let (cpu, _bus) = step_one_load_store(0xac89_0001, 0x0000_0000);
        assert_address_error(&cpu, 5, 0x0000_0001, 0xbfc0_0000);
    }

    #[test]
    fn op_sh_misaligned_addr_raises_ades() {
        let (cpu, _bus) = step_one_load_store(0xa489_0001, 0x0000_0000);
        assert_address_error(&cpu, 5, 0x0000_0001, 0xbfc0_0000);
    }

    #[test]
    fn hle_unresolved_exception_uses_guest_thread_frame_and_resumes() {
        let mut bus = Bus::new_without_bios();
        bus.enable_hle_bios();
        bus.write32(crate::hle_bios::UNRESOLVED_HANDLER_PTR, 0x8001_2340);
        let mut cpu = Cpu::new();
        cpu.pc = 0x8001_0000;
        cpu.gprs[5] = 0xcafe_babe;

        cpu.raise_address_error(ExceptionCode::AddressErrorStore, 0x1f80_104a, &mut bus);
        assert_eq!(cpu.pending_exception_pc, Some(0x8001_2340));
        assert!(cpu.hle_exception_active);
        // The frame lands in the current thread's TCB, found via [[0x108]].
        let tcb = crate::hle_kernel::current_tcb(&bus);
        assert_ne!(tcb, 0);
        use crate::hle_bios::{TCB_CAUSE, TCB_REGISTERS, TCB_RETURN_PC};
        assert_eq!(bus.read32(tcb + TCB_REGISTERS + 5 * 4), 0xcafe_babe);
        assert_eq!(bus.read32(tcb + TCB_RETURN_PC), 0x8001_0000);
        assert_eq!(
            (bus.read32(tcb + TCB_CAUSE) >> 2) & 0x1f,
            ExceptionCode::AddressErrorStore as u32
        );

        // The guest handler skips the faulting instruction before returning.
        bus.write32(tcb + TCB_RETURN_PC, 0x8001_0004);
        cpu.gprs[5] = 0;
        cpu.finish_hle_exception(&mut bus);
        assert_eq!(cpu.pc, 0x8001_0004);
        assert_eq!(cpu.gprs[5], 0xcafe_babe);
        assert!(!cpu.hle_exception_active);
        assert_eq!(cpu.isr_depth, 0);
    }

    #[test]
    fn hle_unresolved_exception_ignores_the_default_a40_slot() {
        let mut bus = Bus::new_without_bios();
        bus.enable_hle_bios();
        let mut cpu = Cpu::new();
        cpu.pc = 0x8001_0000;
        cpu.raise_address_error(ExceptionCode::AddressErrorStore, 0x1f80_104a, &mut bus);
        assert!(!cpu.hle_exception_active);
        assert_eq!(cpu.pending_exception_pc, Some(0x8000_0080));
    }

    #[test]
    fn hle_table_entries_dispatch_to_traps_or_guest_code() {
        let mut bus = Bus::new_without_bios();
        bus.enable_hle_bios();
        let mut cpu = Cpu::new();
        // Direct call of the RAM table entry for A(1Bh) strlen.
        bus.write32(0x8002_0000, u32::from_le_bytes(*b"abc\0"));
        let entry = bus.read32(crate::hle_kernel::A0_TABLE + 4 * 0x1b);
        cpu.pc = entry;
        cpu.gprs[4] = 0x8002_0000;
        cpu.gprs[31] = 0x8001_0000;
        cpu.step(&mut bus).unwrap();
        assert_eq!((cpu.pc(), cpu.gprs[2]), (0x8001_0000, 3));

        // A guest replacement of an entry is jumped to by the vector.
        bus.write32(crate::hle_kernel::A0_TABLE + 4 * 0x1b, 0x8003_0000);
        cpu.pc = 0xa0;
        cpu.gprs[9] = 0x1b;
        cpu.gprs[2] = 0x55;
        cpu.step(&mut bus).unwrap();
        assert_eq!(
            (cpu.pc(), cpu.gprs[2], cpu.gprs[31]),
            (0x8003_0000, 0x55, 0x8001_0000)
        );
    }

    #[test]
    fn hle_longjmp_restores_callee_saved_registers_and_returns_value() {
        let mut bus = Bus::new_without_bios();
        bus.enable_hle_bios();
        let mut cpu = Cpu::new();
        for r in [16usize, 23, 28, 29, 30] {
            cpu.gprs[r] = 0x1000 + r as u32;
        }
        cpu.pc = 0xa0;
        cpu.gprs[9] = 0x13;
        cpu.gprs[4] = 0x8002_0000;
        cpu.gprs[31] = 0x8001_0040;
        cpu.step(&mut bus).unwrap();
        assert_eq!((cpu.pc(), cpu.gprs[2]), (0x8001_0040, 0));

        for r in [16usize, 23, 28, 29, 30] {
            cpu.gprs[r] = 0;
        }
        cpu.pc = 0xa0;
        cpu.gprs[9] = 0x14;
        cpu.gprs[4] = 0x8002_0000;
        cpu.gprs[5] = 0;
        cpu.gprs[31] = 0x8005_0000;
        cpu.step(&mut bus).unwrap();
        assert_eq!(
            (cpu.pc(), cpu.gprs[2]),
            (0x8001_0040, 0),
            "0 is not bumped to 1"
        );
        for r in [16usize, 23, 28, 29, 30] {
            assert_eq!(cpu.gprs[r], 0x1000 + r as u32);
        }
    }

    /// Run the CPU until `pc` reaches `stop` (or a step budget ends).
    fn run_until(cpu: &mut Cpu, bus: &mut Bus, stop: u32, budget: u32) {
        for _ in 0..budget {
            if cpu.pc == stop {
                return;
            }
            cpu.step(bus).unwrap();
        }
        panic!("pc {:#010x} never reached {stop:#010x}", cpu.pc);
    }

    fn put_code(bus: &mut Bus, base: u32, words: &[u32]) {
        for (i, w) in words.iter().enumerate() {
            bus.write32(base + 4 * i as u32, *w);
        }
    }

    #[test]
    fn hle_critical_section_syscalls_go_through_the_guest_exception_handler() {
        let mut bus = Bus::new_without_bios();
        bus.enable_hle_bios();
        let mut cpu = Cpu::new();
        cpu.cop0[12] = 0x401;
        // li a0,1; syscall; nop; li a0,2; syscall; nop; b .; nop
        put_code(
            &mut bus,
            0x8001_0000,
            &[0x2404_0001, 0x0c, 0, 0x2404_0002, 0x0c, 0, 0x1000_ffff, 0],
        );
        cpu.pc = 0x8001_0000;
        run_until(&mut cpu, &mut bus, 0x8001_000c, 2000);
        assert_eq!(cpu.cop0[12] & 0x401, 0, "EnterCriticalSection");
        assert_eq!(cpu.gprs[2], 1, "IRQs were enabled");
        assert_eq!(cpu.exception_counts()[ExceptionCode::Syscall as usize], 1);
        run_until(&mut cpu, &mut bus, 0x8001_0018, 2000);
        assert_eq!(cpu.cop0[12] & 0x401, 0x401, "ExitCriticalSection");
    }

    #[test]
    fn hle_vblank_irq_delivers_the_root_counter_event_and_returns() {
        let mut bus = Bus::new_without_bios();
        bus.enable_hle_bios();
        let mut cpu = Cpu::new();
        let ex = crate::hle_exceptions::code();
        // Open and enable a mark-ready event for F2000003h/2 (VBlank).
        let ev = crate::hle_exceptions::open_event(&mut bus, 0xf200_0003, 2, 0x2000, 0);
        crate::hle_exceptions::set_event_enabled(&mut bus, ev, true);
        bus.write32(0x1f80_1074, 1); // I_MASK: VBlank
                                     // Spin with IRQs enabled until the event is ready.
        put_code(&mut bus, 0x8001_0000, &[0x1000_ffff, 0]);
        cpu.pc = 0x8001_0000;
        cpu.gprs[5] = 0xcafe_babe;
        cpu.cop0[12] = 0x401;
        let mut delivered = false;
        for _ in 0..3_000_000 {
            cpu.step(&mut bus).unwrap();
            if crate::hle_exceptions::test_event(&mut bus, ev) {
                delivered = true;
                break;
            }
        }
        assert!(delivered, "VBlank event delivered");
        // Back in the loop through ReturnFromException, with the frame
        // restored and the IRQ acknowledged.
        let mut left_through_rfe = false;
        for _ in 0..5000 {
            if cpu.pc == 0x8001_0000 {
                break;
            }
            left_through_rfe |= cpu.pc == ex.return_from_exception;
            cpu.step(&mut bus).unwrap();
        }
        assert!(left_through_rfe);
        assert_eq!(cpu.pc, 0x8001_0000);
        assert_eq!(cpu.gprs[5], 0xcafe_babe);
        assert_eq!(cpu.cop0[12] & 0x401, 0x401);
        assert_eq!(bus.read32(0x1f80_1070) & 1, 0, "VBlank acknowledged");
    }

    #[test]
    fn hle_exception_vector_and_its_garbage_copy_follow_psx_spx() {
        let mut bus = Bus::new_without_bios();
        bus.enable_hle_bios();
        // psx-spx "BIOS Memory Map": lui k0,0 / addiu k0,k0,0C80h / jr k0 /
        // nop at 80h, the same at 0 with the first word smashed to 3.
        let vector = [0x3c1a_0000, 0x275a_0c80, 0x0340_0008, 0];
        for (i, w) in vector.iter().enumerate() {
            assert_eq!(bus.read32(0x80 + 4 * i as u32), *w);
        }
        assert_eq!(bus.read32(0), 3);
        assert_eq!(bus.read32(4), vector[1]);
    }

    #[test]
    fn hle_handler_keeps_the_layout_kernel_patches_expect() {
        use crate::hle_asm::*;
        let mut bus = Bus::new_without_bios();
        bus.enable_hle_bios();
        let base = crate::hle_kernel::EXCEPTION_HANDLER;
        assert_eq!(bus.read32(crate::hle_kernel::C0_TABLE + 4 * 6), base);
        // +28h..+3Bh: the words psx-spx's verifying patch compares.
        let mut a = Asm::new(0);
        a.sw(AT, 4, K0);
        a.sw(V0, 8, K0);
        a.sw(V1, 0xc, K0);
        a.sw(RA, 0x7c, K0);
        a.mfc0(V1, 14);
        a.nop();
        for (i, w) in a.finish().iter().enumerate() {
            assert_eq!(bus.read32(base + 0x28 + 4 * i as u32), *w);
        }
        // Four empty 4-word slots at +70h.
        for i in 0..16 {
            assert_eq!(bus.read32(base + 0x70 + 4 * i), 0);
        }
    }

    #[test]
    fn hle_interrupt_on_a_gte_command_returns_past_it() {
        let mut bus = Bus::new_without_bios();
        bus.enable_hle_bios();
        let mut cpu = Cpu::new();
        // A GTE command at 80010000h, as if an interrupt arrived on it, with
        // no IRQ left pending: every chain passes and the default exit
        // buffer leads to ReturnFromException.
        put_code(&mut bus, 0x8001_0000, &[0x4a00_0001, 0, 0x1000_ffff, 0]);
        cpu.cop0[13] = 0;
        cpu.cop0[14] = 0x8001_0000;
        cpu.cop0[12] = 0x404;
        cpu.pc = 0x8000_0080;
        for _ in 0..5000 {
            if cpu.pc == 0x8001_0000 || cpu.pc == 0x8001_0004 {
                break;
            }
            cpu.step(&mut bus).unwrap();
        }
        assert_eq!(cpu.pc, 0x8001_0004);
        assert_eq!(cpu.cop0[12] & 1, 1, "RFE restored IEc");
    }

    #[test]
    fn hle_chain_second_function_gets_the_first_ones_value() {
        let mut bus = Bus::new_without_bios();
        bus.enable_hle_bios();
        let mut cpu = Cpu::new();
        // First function: v0 = 55h. Second: [80020000h] = a0. Both return.
        put_code(&mut bus, 0x8003_0000, &[0x03e0_0008, 0x2402_0055]);
        put_code(
            &mut bus,
            0x8003_0100,
            &[0x3c08_8002, 0x03e0_0008, 0xad04_0000],
        );
        let element = 0x8004_0000;
        bus.write32(element + 4, 0x8003_0100);
        bus.write32(element + 8, 0x8003_0000);
        crate::hle_exceptions::enq_int(&mut bus, 0, element);
        // li a0,0; syscall; b .; nop
        put_code(&mut bus, 0x8001_0000, &[0x2404_0000, 0x0c, 0x1000_ffff, 0]);
        cpu.pc = 0x8001_0000;
        run_until(&mut cpu, &mut bus, 0x8001_0008, 3000);
        assert_eq!(bus.read32(0x8002_0000), 0x55);
    }

    #[test]
    fn hle_change_thread_switches_and_comes_back_with_one() {
        let mut bus = Bus::new_without_bios();
        bus.enable_hle_bios();
        let mut cpu = Cpu::new();
        let thread = crate::hle_exceptions::open_thread(&mut bus, 0x8003_0000, 0x8004_0000, 0x1234);
        assert_eq!(thread, 0xff00_0001);
        // Main: ChangeTh(thread) through the B0 vector, then spin.
        // li a0,thread (lui/ori); li t1,10h; li t2,B0h; jalr t2; nop; b .; nop
        put_code(
            &mut bus,
            0x8001_0000,
            &[
                0x3c04_ff00,
                0x3484_0001,
                0x2409_0010,
                0x240a_00b0,
                0x0140_f809,
                0,
                0x1000_ffff,
                0,
            ],
        );
        // Thread: ChangeTh(FF000000h) back.
        put_code(
            &mut bus,
            0x8003_0000,
            &[
                0x3c04_ff00,
                0x2409_0010,
                0x240a_00b0,
                0x0140_f809,
                0,
                0x1000_ffff,
                0,
            ],
        );
        cpu.gprs[29] = 0x801f_ff00;
        cpu.pc = 0x8001_0000;
        run_until(&mut cpu, &mut bus, 0x8003_0000, 5000);
        assert_eq!(cpu.gprs[29], 0x8004_0000, "sp from OpenTh");
        assert_eq!(cpu.gprs[28], 0x1234, "gp from OpenTh");
        run_until(&mut cpu, &mut bus, 0x8001_0018, 5000);
        assert_eq!(cpu.gprs[2], 1);
        assert_eq!(cpu.gprs[29], 0x801f_ff00);
    }

    #[test]
    fn hle_deliver_event_calls_callbacks_or_marks_ready() {
        let mut bus = Bus::new_without_bios();
        bus.enable_hle_bios();
        let mut cpu = Cpu::new();
        // Callback: [80020000h] = 77h.
        put_code(
            &mut bus,
            0x8003_0000,
            &[0x3c08_8002, 0x2409_0077, 0x03e0_0008, 0xad09_0000],
        );
        let callback =
            crate::hle_exceptions::open_event(&mut bus, 0xf300_0001, 4, 0x1000, 0x8003_0000);
        let ready = crate::hle_exceptions::open_event(&mut bus, 0xf300_0001, 4, 0x2000, 0);
        let other = crate::hle_exceptions::open_event(&mut bus, 0xf300_0001, 8, 0x2000, 0);
        for ev in [callback, ready, other] {
            crate::hle_exceptions::set_event_enabled(&mut bus, ev, true);
        }
        put_code(&mut bus, 0x8001_0000, &[0x1000_ffff, 0]);
        cpu.gprs[4] = 0xf300_0001;
        cpu.gprs[5] = 4;
        cpu.gprs[9] = 0x07;
        cpu.gprs[29] = 0x801f_ff00;
        cpu.gprs[31] = 0x8001_0000;
        cpu.pc = 0xb0;
        run_until(&mut cpu, &mut bus, 0x8001_0000, 5000);
        assert_eq!(bus.read32(0x8002_0000), 0x77);
        assert!(
            !crate::hle_exceptions::test_event(&mut bus, callback),
            "callbacks stay busy"
        );
        assert!(crate::hle_exceptions::test_event(&mut bus, ready));
        assert!(!crate::hle_exceptions::test_event(&mut bus, other));
    }

    #[test]
    fn hle_deq_int_unlinks_an_element_anywhere_in_the_chain() {
        let mut bus = Bus::new_without_bios();
        bus.enable_hle_bios();
        let (a, b, c) = (0x8004_0000, 0x8004_0010, 0x8004_0020);
        for e in [a, b, c] {
            crate::hle_exceptions::enq_int(&mut bus, 2, e);
        }
        assert_eq!(crate::hle_exceptions::deq_int(&mut bus, 2, b), b);
        assert_eq!(crate::hle_exceptions::deq_int(&mut bus, 2, b), 0);
        let excb = bus.read32(crate::hle_kernel::TOT);
        assert_eq!(bus.read32(excb + 16), c);
        assert_eq!(bus.read32(c), a);
    }

    #[test]
    fn hle_default_irq_handler_delivers_and_acknowledges_when_asked() {
        let mut bus = Bus::new_without_bios();
        bus.enable_hle_bios();
        let mut cpu = Cpu::new();
        // Let VBlank reach priority 3: the root-counter handler keeps the
        // IRQ, and the default handler acknowledges IRQ0 itself.
        crate::hle_exceptions::change_clear_rcnt(&mut bus, 3, 0);
        crate::hle_exceptions::set_irq_autoack(&mut bus, 0, 1);
        let ev = crate::hle_exceptions::open_event(&mut bus, 0xf000_0001, 0x1000, 0x2000, 0);
        crate::hle_exceptions::set_event_enabled(&mut bus, ev, true);
        bus.write32(0x1f80_1074, 1);
        put_code(&mut bus, 0x8001_0000, &[0x1000_ffff, 0]);
        cpu.pc = 0x8001_0000;
        cpu.cop0[12] = 0x401;
        let mut delivered = false;
        for _ in 0..3_000_000 {
            cpu.step(&mut bus).unwrap();
            if crate::hle_exceptions::test_event(&mut bus, ev) {
                delivered = true;
                break;
            }
        }
        assert!(delivered);
        run_until(&mut cpu, &mut bus, 0x8001_0000, 5000);
        assert_eq!(bus.read32(0x1f80_1070) & 1, 0, "IRQ0 acknowledged");
    }

    #[test]
    fn aligned_lw_does_not_raise() {
        // Sanity: aligned access leaves COP0 untouched.
        let (cpu, _bus) = step_one_load_store(0x8c89_0000, 0xbfc0_0000);
        assert_eq!(cpu.cop0[8], 0, "BadVaddr must not be touched");
        assert_eq!(cpu.cop0[13], 0, "Cause must not be touched");
        assert_eq!(cpu.pc(), 0xbfc0_0004, "should advance, not vector");
    }

    #[test]
    fn misaligned_lw_does_not_charge_memory_cycle() {
        // A trapping LW bills the uncached BIOS instruction fetch and its
        // issue cycle, but no data-read stalls because alignment is checked
        // before the memory transaction.
        let (_cpu, bus) = step_one_load_store(0x8c89_0001, 0xbfc0_0000);
        assert_eq!(bus.cycles(), 32 + cycle_cost(0) as u64);
    }

    #[test]
    fn scratchpad_instruction_fetch_raises_ibe_before_icache_lookup() {
        let mut bus = Bus::new_without_bios();
        let mut cpu = Cpu::new();
        cpu.pc = 0x1f80_0000;
        cpu.cache_control = CACHE_CONTROL_BIOS_NORMAL;

        // Seed the matching cache line with a valid NOP. The architectural
        // executable-region check must win even over an apparent cache hit.
        cpu.instruction_cache.write_data(cpu.pc, 0);
        cpu.instruction_cache.write_tag(cpu.pc, 0xf);

        cpu.step(&mut bus).expect("IBE enters the exception vector");

        assert_eq!((cpu.cop0[13] >> 2) & 0x1f, 6);
        assert_eq!(cpu.cop0[8], 0x1f80_0000);
        assert_eq!(cpu.cop0[14], 0x1f80_0000);
        assert_eq!(cpu.pc(), 0x8000_0080);
        assert_eq!(cpu.exception_counts()[6], 1);
    }

    #[test]
    #[cfg(not(feature = "devkit-ram"))] // Writes the last word of the retail 2 MiB.
    fn instruction_fetch_fault_in_delay_slot_sets_bd_and_branch_epc() {
        let mut bus = Bus::new_without_bios();
        // Last executable word of the 8 MiB RAM mirror: J 0x80001000.
        // Its sequential delay-slot address is 0x80800000, just outside the
        // mirror and therefore raises IBE before the pending jump commits.
        let jump = 0x0800_0000 | ((0x8000_1000u32 >> 2) & 0x03ff_ffff);
        bus.write32(0x001f_fffc, jump);
        let mut cpu = Cpu::new();
        cpu.pc = 0x807f_fffc;
        cpu.cache_control = CACHE_CONTROL_BIOS_NORMAL;

        cpu.step(&mut bus).expect("jump");
        assert_eq!(cpu.pc(), 0x8080_0000);
        cpu.step(&mut bus).expect("delay-slot IBE");

        assert_eq!((cpu.cop0[13] >> 2) & 0x1f, 6);
        assert_ne!(cpu.cop0[13] & (1 << 31), 0, "CAUSE.BD");
        assert_eq!(cpu.cop0[8], 0x8080_0000);
        assert_eq!(cpu.cop0[14], 0x807f_fffc);
        assert_eq!(cpu.pc(), 0x8000_0080);
    }

    #[test]
    fn exact_icache_refill_event_reports_victim_and_miss_kind() {
        let mut bus = Bus::new_without_bios();
        bus.write32(0x0000_1000, 0);
        bus.write32(0x0000_2000, 0);
        let mut cpu = Cpu::new();
        cpu.cache_control = CACHE_CONTROL_BIOS_NORMAL;
        cpu.set_instruction_cache_event_profile_enabled(true);

        cpu.pc = 0x8000_1000;
        cpu.step(&mut bus).expect("first cached NOP");
        let first = cpu
            .take_instruction_cache_refill_event()
            .expect("first tag refill");
        assert_eq!(first.fetch_pc, 0x8000_1000);
        assert_eq!(first.cache_set, 0);
        assert_eq!(first.incoming_line, 0x0000_1000);
        assert_eq!(first.victim_valid_mask, 0);
        assert_eq!(first.miss_kind, InstructionCacheMissKind::Tag);
        assert_eq!(first.fill_words, 4);

        cpu.pc = 0x8000_2000;
        cpu.step(&mut bus).expect("same-set replacement NOP");
        let second = cpu
            .take_instruction_cache_refill_event()
            .expect("replacement refill");
        assert_eq!(second.incoming_line, 0x0000_2000);
        assert_eq!(second.victim_line, 0x0000_1000);
        assert_eq!(second.victim_valid_mask, 0xf);
        assert_eq!(second.miss_kind, InstructionCacheMissKind::Tag);
        assert!(second.stall_cycles > 0);
    }

    #[test]
    fn scratchpad_log_counts_accesses_by_pc_and_line() {
        let mut cpu = Cpu::new();
        cpu.enable_scratchpad_log();
        cpu.gprs[8] = memory::scratchpad::BASE;
        cpu.gprs[9] = 0x8000_1000;
        // LW $t1, 0x44($t0) at 0x8001_0000 twice (line 2), SW $t1, 0($t0) at 0x8001_0004 (line 0), and a
        // main-RAM load that must not be logged.
        let lw_line2 = (0x23u32 << 26) | (8u32 << 21) | (9u32 << 16) | 0x44;
        let sw_line0 = (0x2bu32 << 26) | (8u32 << 21) | (9u32 << 16);
        let lw_ram = (0x23u32 << 26) | (9u32 << 21) | (10u32 << 16);
        cpu.profile_instruction_class(0x8001_0000, lw_line2, false);
        cpu.profile_instruction_class(0x8001_0000, lw_line2, false);
        cpu.profile_instruction_class(0x8001_0004, sw_line0, false);
        cpu.profile_instruction_class(0x8001_0008, lw_ram, false);
        let log = cpu.take_scratchpad_log();
        assert_eq!(log.len(), 2);
        assert_eq!(log[&(0x8001_0000, 2)], 2);
        assert_eq!(log[&(0x8001_0004, 0)], 1);
        assert!(
            cpu.take_scratchpad_log().is_empty(),
            "taking the log empties it"
        );
    }

    #[test]
    fn instruction_class_profile_counts_delay_width_region_and_units() {
        let mut cpu = Cpu::new();
        cpu.gprs[29] = memory::scratchpad::BASE;

        // LB $t0, 0($sp), followed by a delay-slot NOP observation.
        let lb_sp = (0x20u32 << 26) | (29u32 << 21) | (8u32 << 16);
        cpu.profile_instruction_class(0, lb_sp, false);
        cpu.profile_instruction_class(0, 0, true);
        // One GTE command, one LUI, one JALR and one MULT.
        cpu.profile_instruction_class(0, 0x4a00_0001, false);
        cpu.profile_instruction_class(0, 0x3c08_1234, false);
        cpu.profile_instruction_class(0, (8u32 << 21) | (31u32 << 11) | 0x09, false);
        cpu.profile_instruction_class(0, (8u32 << 21) | (9u32 << 16) | 0x18, false);

        let profile = cpu.instruction_class_profile();
        assert_eq!(profile.instructions, 6);
        assert_eq!(profile.byte_loads, 1);
        assert_eq!(profile.scratchpad_accesses, 1);
        assert_eq!(profile.sp_relative_loads, 1);
        assert_eq!(profile.nops, 1);
        assert_eq!(profile.delay_slot_instructions, 1);
        assert_eq!(profile.delay_slot_nops, 1);
        assert_eq!(profile.gte_commands, 1);
        assert_eq!(profile.lui, 1);
        assert_eq!(profile.jalr, 1);
        assert_eq!(profile.multiply, 1);
    }

    // -- strict Expansion 2 stores (bus/exp2_strict.rs) ------------------------

    #[cfg(feature = "strict-exp2")]
    const LUI_T0_KSEG1_EXP2: u32 = 0x3c08_bf80; // lui $t0, 0xbf80
    #[cfg(feature = "strict-exp2")]
    const ORI_T0_PORT: u32 = 0x3508_2080; // ori $t0, $t0, 0x2080: the debug console port
    #[cfg(feature = "strict-exp2")]
    const ADDIU_T1_H: u32 = 0x2409_0048; // addiu $t1, $zero, 'H'
    #[cfg(feature = "strict-exp2")]
    const ADDIU_T1_NL: u32 = 0x2409_000a; // addiu $t1, $zero, '\n'
    #[cfg(feature = "strict-exp2")]
    const SB_T1_T0: u32 = 0xa109_0000;
    #[cfg(feature = "strict-exp2")]
    const SH_T1_T0: u32 = 0xa509_0000;
    #[cfg(feature = "strict-exp2")]
    const SW_T1_T0: u32 = 0xad09_0000;
    #[cfg(feature = "strict-exp2")]
    const SWL_T1_T0: u32 = 0xa909_0000;
    #[cfg(feature = "strict-exp2")]
    const SWR_T1_T0: u32 = 0xb909_0000;
    #[cfg(feature = "strict-exp2")]
    const SWC2_T1_T0: u32 = 0xe909_0000;
    #[cfg(feature = "strict-exp2")]
    const LB_T2_T0: u32 = 0x810a_0000;
    #[cfg(feature = "strict-exp2")]
    const BEQ_ZERO_ZERO_PLUS1: u32 = 0x1000_0001;

    /// A CPU at the reset vector that runs `words`, on a bus with strict
    /// Expansion 2 stores `strict`.
    #[cfg(feature = "strict-exp2")]
    fn exp2_machine(words: &[u32], strict: bool) -> (Cpu, Bus) {
        let mut bus = Bus::new(synthetic_bios_with_words(words)).unwrap();
        bus.set_expansion2_strict(strict);
        let mut cpu = Cpu::new();
        // CU2 on, so SWC2 reaches the bus.
        cpu.cop0[12] |= 1 << 30;
        (cpu, bus)
    }

    #[cfg(feature = "strict-exp2")]
    fn run_steps(cpu: &mut Cpu, bus: &mut Bus, steps: usize) {
        for _ in 0..steps {
            cpu.step(bus).expect("op decodes");
        }
    }

    #[cfg(feature = "strict-exp2")]
    fn assert_data_bus_error(cpu: &Cpu, epc: u32, delay_slot: bool) {
        assert_eq!((cpu.cop0[13] >> 2) & 0x1f, 7, "ExcCode is DBE");
        assert_eq!(cpu.cop0[13] >> 31, delay_slot as u32, "CAUSE.BD");
        assert_eq!(cpu.cop0[14], epc, "EPC");
        assert_eq!(cpu.cop0[8], 0, "a bus error leaves BadVaddr alone");
        assert_eq!(cpu.pc(), 0x8000_0080, "vector");
    }

    #[cfg(feature = "strict-exp2")]
    #[test]
    fn strict_exp2_store_beyond_the_128_byte_window_raises_a_data_bus_error() {
        for store in [
            SB_T1_T0, SH_T1_T0, SW_T1_T0, SWL_T1_T0, SWR_T1_T0, SWC2_T1_T0,
        ] {
            let (mut cpu, mut bus) =
                exp2_machine(&[LUI_T0_KSEG1_EXP2, ORI_T0_PORT, ADDIU_T1_H, store], true);
            bus.watch_debug_console(vec![b"H".to_vec()]);
            run_steps(&mut cpu, &mut bus, 4);
            assert_data_bus_error(&cpu, 0xbfc0_000c, false);
            // The store never reached the port.
            assert!(bus.console_watch_hit().is_none(), "store {store:08x}");
        }
    }

    #[cfg(feature = "strict-exp2")]
    #[test]
    fn strict_exp2_store_in_a_branch_delay_slot_reports_the_branch() {
        let (mut cpu, mut bus) = exp2_machine(
            &[
                LUI_T0_KSEG1_EXP2,
                ORI_T0_PORT,
                BEQ_ZERO_ZERO_PLUS1,
                SB_T1_T0,
            ],
            true,
        );
        run_steps(&mut cpu, &mut bus, 4);
        assert_data_bus_error(&cpu, 0xbfc0_0008, true);
    }

    #[cfg(feature = "strict-exp2")]
    #[test]
    fn default_mode_still_prints_on_the_debug_console_port() {
        let (mut cpu, mut bus) = exp2_machine(
            &[
                LUI_T0_KSEG1_EXP2,
                ORI_T0_PORT,
                ADDIU_T1_H,
                SB_T1_T0,
                ADDIU_T1_NL,
                SB_T1_T0,
            ],
            false,
        );
        bus.watch_debug_console(vec![b"H".to_vec()]);
        run_steps(&mut cpu, &mut bus, 6);
        assert_eq!(cpu.cop0[13], 0, "no exception");
        assert_eq!(bus.console_watch_hit(), Some(&b"H"[..]));
    }

    #[cfg(feature = "strict-exp2")]
    #[test]
    fn strict_exp2_store_inside_the_window_does_not_fault() {
        for strict in [false, true] {
            let (mut cpu, mut bus) = exp2_machine(
                &[
                    LUI_T0_KSEG1_EXP2,
                    ORI_T0_PORT - 1, // ori $t0, $t0, 0x207f: the last byte of the window
                    ADDIU_T1_H,
                    SB_T1_T0,
                ],
                strict,
            );
            run_steps(&mut cpu, &mut bus, 4);
            assert_eq!(cpu.cop0[13], 0, "strict={strict}");
            assert_eq!(cpu.pc(), 0xbfc0_0010, "strict={strict}");
        }
    }

    #[cfg(feature = "strict-exp2")]
    #[test]
    fn strict_exp2_window_follows_the_size_register() {
        // Size field 11: a 2 KiB window, which holds the port at offset 0x80.
        let (mut cpu, mut bus) = exp2_machine(
            &[LUI_T0_KSEG1_EXP2, ORI_T0_PORT, ADDIU_T1_H, SB_T1_T0],
            true,
        );
        bus.write32(0x1f80_101c, 0x000b_0777);
        run_steps(&mut cpu, &mut bus, 4);
        assert_eq!(cpu.cop0[13], 0);
        // Back to 128 bytes: faults again.
        let (mut cpu, mut bus) = exp2_machine(
            &[LUI_T0_KSEG1_EXP2, ORI_T0_PORT, ADDIU_T1_H, SB_T1_T0],
            true,
        );
        bus.write32(0x1f80_101c, 0x000b_0777);
        bus.write32(0x1f80_101c, 0x0007_0777);
        run_steps(&mut cpu, &mut bus, 4);
        assert_data_bus_error(&cpu, 0xbfc0_000c, false);
    }

    #[cfg(feature = "strict-exp2")]
    #[test]
    fn strict_exp2_models_stores_only() {
        // A load from beyond the window does not fault: no console evidence
        // says it does.
        let (mut cpu, mut bus) = exp2_machine(&[LUI_T0_KSEG1_EXP2, ORI_T0_PORT, LB_T2_T0, 0], true);
        run_steps(&mut cpu, &mut bus, 4);
        assert_eq!(cpu.cop0[13], 0);
    }
}
