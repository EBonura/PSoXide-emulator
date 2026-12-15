//! Decoded-block cache: the interpreter's front end, shared with the
//! recompiler.
//!
//! A block is straight-line code read out of the instruction cache: up to
//! [`MAX_BLOCK_OPS`] words starting at some PC, ending after the delay slot
//! of the first branch, after a terminator (an instruction that can change
//! the status register or always traps), or before the first word that is
//! not a cache hit. Each word is decoded once into a [`DecodedOp`].
//!
//! A block stays valid while the I-cache lines it was read from are
//! unchanged ([`InstructionCache::generation`]): every word is then still a
//! hit with the same value, so executing from the block is executing what
//! the fetch would have returned. Main RAM is not consulted: like the
//! hardware, the cache keeps serving stale code after RAM changes.
//!
//! Entering a block requires the state in which a fetch is a plain cache
//! hit with nothing to account ([`Cpu::block_entry_ok`]); the per-op
//! executor in `cpu.rs` then runs each op through the interpreter's own
//! back half ([`Cpu::execute_fetched`]).
//!
//! [`InstructionCache::generation`]: super::icache::InstructionCache::generation

use super::*;
use crate::bus::RamStamp;

/// Longest block, in instructions.
pub const MAX_BLOCK_OPS: usize = 64;
/// I-cache lines a block can span (64 words from any alignment).
const MAX_LINES: usize = MAX_BLOCK_OPS / 4 + 1;
/// Main RAM size; blocks are indexed by physical word within one mirror.
const RAM_BYTES: u32 = crate::ram::SIZE as u32;

/// How an instruction may sit in a block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum OpClass {
    /// Register arithmetic that cannot trap: reads and writes GPRs only
    /// (shifts, ADDU/SUBU, logic, SLT*, ADDIU, SLTI*, ANDI/ORI/XORI, LUI).
    Alu,
    /// Branch or jump; the next op is its delay slot and ends the block.
    Branch,
    /// Load from memory (LB, LH, LWL, LW, LBU, LHU, LWR, LWC2).
    Load,
    /// Store to memory (SB, SH, SWL, SW, SWR, SWC2).
    Store,
    /// Everything else that keeps running the block: trapping adds
    /// (ADD/ADDI/SUB), multiply/divide and HI/LO moves, MFC0, GTE register
    /// moves (MFC2/CFC2/MTC2/CTC2).
    Other,
    /// A GTE command. The interrupt-versus-GTE hazard is sampled around it.
    GteCommand,
    /// Ends the block after it runs: SYSCALL, BREAK, COP0 other than MFC0
    /// (MTC0 and RFE change the status register), absent coprocessors.
    Terminator,
}

/// Flag bits of [`DecodedOp::flags`].
pub mod op_flags {
    /// The op sits in the delay slot of the block's branch.
    pub const DELAY_SLOT: u8 = 1 << 0;
    /// The op is the last of its block.
    pub const LAST: u8 = 1 << 1;
    /// Primary opcode `>= 0x20`: the op uses the data bus (loads, stores,
    /// coprocessor memory ops). Ends a load shadow.
    pub const TOUCHES_BUS: u8 = 1 << 2;
    /// The batch executor ([`Cpu::run_fast`]) may run the op: register
    /// arithmetic, branches, CPU loads and stores, and the [`OpClass::Other`]
    /// ops outside delay slots. GTE commands and terminators never.
    ///
    /// [`Cpu::run_fast`]: super::Cpu
    pub const BATCH: u8 = 1 << 3;
    /// The next op in the block is a GTE command (from the cached words;
    /// holds for RAM too while the block's RAM check does).
    pub const NEXT_GTE: u8 = 1 << 4;
}

/// One decoded instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DecodedOp {
    /// The instruction word, as the I-cache holds it.
    pub word: u32,
    /// What kind of instruction it is.
    pub class: OpClass,
    /// [`op_flags`] bits.
    pub flags: u8,
    /// `rs` field.
    pub rs: u8,
    /// `rt` field.
    pub rt: u8,
    /// Operation within its class, for a one-level dispatch: the SPECIAL
    /// function field plus `0x40` for primary opcode 0, else the primary
    /// opcode.
    pub handler: u8,
}

/// Classify one instruction word for block building. `None`: the word
/// cannot be executed from a block (an encoding the interpreter rejects);
/// the block stops before it and the interpreter reports the error.
///
/// Table-driven: the class of a word depends on the primary opcode, and for
/// four opcodes on one more field, so the answer is one load at a key built
/// without branches ([`class_key`]) from [`CLASS_TABLE`], which is made out
/// of [`classify_by_fields`] (the definition) at compile time. The words of
/// a program are in no order the branch predictor can learn, so a `match` on
/// them costs a misprediction a word.
#[inline(always)]
pub fn classify(word: u32) -> Option<OpClass> {
    CLASS_TABLE[class_key(word)]
}

/// Index into [`CLASS_TABLE`]: the primary opcode (0..64), except that the
/// SPECIAL opcode selects by its function field (64..128), COP2 by bit 25
/// (128, 129), REGIMM by whether `rt` names a branch (130, 131) and COP0 by
/// whether `rs` is zero, a register move (132, 133).
#[inline(always)]
fn class_key(word: u32) -> usize {
    let op = word >> 26;
    let mut key = op;
    key = if op == 0 { 64 + (word & 0x3f) } else { key };
    key = if op == 0x12 {
        128 + ((word >> 25) & 1)
    } else {
        key
    };
    key = if op == 1 {
        130 + u32::from((word >> 16) & 0x1f & !0x11 != 0)
    } else {
        key
    };
    key = if op == 0x10 {
        132 + u32::from((word >> 21) & 0x1f != 0)
    } else {
        key
    };
    key as usize
}

static CLASS_TABLE: [Option<OpClass>; 134] = {
    let mut table = [None; 134];
    let mut op = 0;
    while op < 64 {
        table[op] = classify_by_fields((op as u32) << 26);
        op += 1;
    }
    let mut funct = 0;
    while funct < 64 {
        table[64 + funct] = classify_by_fields(funct as u32);
        funct += 1;
    }
    table[128] = classify_by_fields(0x12 << 26);
    table[129] = classify_by_fields((0x12 << 26) | (1 << 25));
    table[130] = classify_by_fields(1 << 26);
    table[131] = classify_by_fields((1 << 26) | (2 << 16));
    table[132] = classify_by_fields(0x10 << 26);
    table[133] = classify_by_fields((0x10 << 26) | (1 << 21));
    table
};

/// The definition [`classify`] tabulates.
const fn classify_by_fields(word: u32) -> Option<OpClass> {
    let op = word >> 26;
    let rs = (word >> 21) & 0x1f;
    let rt = (word >> 16) & 0x1f;
    Some(match op {
        0x00 => match word & 0x3f {
            0x00 | 0x02 | 0x03 | 0x04 | 0x06 | 0x07 => OpClass::Alu,
            0x08 | 0x09 => OpClass::Branch,
            0x0c | 0x0d => OpClass::Terminator,
            0x10..=0x13 | 0x18..=0x1b | 0x20 | 0x22 => OpClass::Other,
            0x21 | 0x23..=0x27 | 0x2a | 0x2b => OpClass::Alu,
            _ => return None,
        },
        0x01 => match rt {
            0x00 | 0x01 | 0x10 | 0x11 => OpClass::Branch,
            _ => return None,
        },
        0x02..=0x07 => OpClass::Branch,
        0x08 => OpClass::Other,
        0x09..=0x0f => OpClass::Alu,
        0x10 if rs == 0 => OpClass::Other,
        0x10 => OpClass::Terminator,
        0x12 if word & 0xfe00_0000 == 0x4a00_0000 => OpClass::GteCommand,
        0x12 => OpClass::Other,
        0x11 | 0x13 => OpClass::Terminator,
        0x20..=0x26 | 0x32 => OpClass::Load,
        0x28..=0x2b | 0x2e | 0x3a => OpClass::Store,
        0x30 | 0x31 | 0x33 | 0x38 | 0x39 | 0x3b => OpClass::Terminator,
        _ => return None,
    })
}

/// One block: decoded ops plus the I-cache lines they were read from.
pub struct Block {
    /// Virtual address of the first op.
    pub vaddr: u32,
    /// The ops, in order.
    pub ops: Vec<DecodedOp>,
    /// Opaque handle for a second tier (the recompiler's code for this
    /// block); 0 for none. Cleared whenever the block is decoded again;
    /// kept when revalidation finds the same words.
    pub native: usize,
    /// Times the block was entered. Diagnostic, for tiering decisions.
    pub hits: u32,
    /// Main RAM held exactly the block's words when last checked, and the
    /// RAM pages have not been written since ([`Cpu::block_ram_matches`]).
    ram_matches: bool,
    /// The RAM word after the last op is a GTE command (as last checked).
    after_is_gte: bool,
    ram_stamp: RamStamp,
    /// The blocks entered from this one lately, as (PC, block index plus
    /// one): a cache in front of the slot table ([`Cpu::batch_enter`]).
    exits: [(u32, u32); 2],
    /// The block lies in the HLE kernel's first 64 KiB of RAM
    /// ([`Cpu::enter_block`]).
    kernel: bool,
    /// The block is one op, cut short because the word after it was not a
    /// hit when it was decoded: it is decoded again once that word is
    /// cached ([`Cpu::enter_block`]).
    short: bool,
    /// For the scratch block of a run of missed lines
    /// ([`Cpu::enter_miss_line`]): the stamp of the RAM pages holding its
    /// words when it was made. The fetch of a line after the first is a miss
    /// of the words decoded then only while the pages are still as stamped.
    run_stamp: RamStamp,
    /// `(line base physical address, generation)` of every I-cache line
    /// the ops were read from.
    lines: [(u32, u32); MAX_LINES],
    line_count: u8,
    /// I-cache epoch at which the lines were last found unchanged.
    checked_epoch: u64,
}

impl Block {
    /// An empty block with room for `capacity` ops.
    fn new(capacity: usize) -> Self {
        Self {
            vaddr: 0,
            ops: Vec::with_capacity(capacity),
            native: 0,
            hits: 0,
            ram_matches: false,
            after_is_gte: false,
            ram_stamp: RamStamp::default(),
            exits: [(0, 0); 2],
            kernel: false,
            short: false,
            run_stamp: RamStamp::default(),
            lines: [(0, 0); MAX_LINES],
            line_count: 0,
            checked_epoch: 0,
        }
    }

    /// Whether the block lies in the HLE kernel area (see
    /// [`Cpu::enter_block`]): a store while running it must leave it.
    pub(crate) fn in_kernel(&self) -> bool {
        self.kernel
    }

    /// The RAM word after the last op is a GTE command, as of the last RAM
    /// check ([`Cpu::block_ram_matches`]).
    pub fn after_is_gte(&self) -> bool {
        self.after_is_gte
    }

    /// Whether every I-cache line the block was read from is unchanged.
    ///
    /// A line that changed may have been refilled with the same code (an
    /// eviction and a later miss on the same words): then every word is
    /// compared against the cache and, when all are still hits with the
    /// same value, the block is kept with the new generations instead of
    /// being decoded again.
    #[inline(always)]
    fn current(&mut self, cache: &InstructionCache) -> bool {
        let epoch = cache.epoch();
        if self.checked_epoch == epoch {
            return true;
        }
        let current = self.lines[..self.line_count as usize]
            .iter()
            .all(|&(phys, generation)| cache.generation(phys) == generation);
        if current || self.revalidate(cache) {
            self.checked_epoch = epoch;
            return true;
        }
        false
    }

    #[inline(never)]
    fn revalidate(&mut self, cache: &InstructionCache) -> bool {
        let base = memory::to_physical(self.vaddr);
        let end = base.wrapping_add(4 * self.ops.len() as u32);
        // Only the words in lines that changed can differ.
        for &(line, generation) in &self.lines[..self.line_count as usize] {
            if cache.generation(line) == generation {
                continue;
            }
            let first = line.max(base);
            let last = (line + 0x10).min(end);
            let ops = &self.ops[(first.wrapping_sub(base) / 4) as usize..]
                [..((last - first) / 4) as usize];
            if !cache.line_holds(
                line,
                ((first - line) / 4) as usize,
                ops.iter().map(|op| op.word),
            ) {
                return false;
            }
        }
        for (phys, generation) in &mut self.lines[..self.line_count as usize] {
            *generation = cache.generation(*phys);
        }
        true
    }
}

/// Where a running block is: the next op to execute and the PC it is
/// expected at. Any other PC (a taken branch, an exception, a debugger
/// write) means the block was left.
#[derive(Clone, Copy, Default)]
pub(super) struct Cursor {
    /// Block index plus one; zero when outside any block.
    pub block: u32,
    /// Index of the next op.
    pub op: u32,
    /// PC of the next op.
    pub pc: u32,
    /// Cache-control register at entry. A store that changes it (the
    /// I-cache enable) leaves the block.
    pub cache_control: u32,
}

mod tier;
pub(in crate::cpu) use tier::DeviceMark;
pub use tier::{tier_batch, BatchState, BlockCompiler, NATIVE_DECLINED};

/// Full lines a run of missed lines can take in after the first.
const RUN_EXTRA_LINES: usize = 3;

/// Words a decoded run of missed lines holds at most: a hit word before it,
/// the first line's four, and [`RUN_EXTRA_LINES`] lines of four
/// ([`Cpu::enter_miss_line`]).
const RUN_WORDS: usize = 1 + 4 + 4 * RUN_EXTRA_LINES;

/// Entries of the table of decoded miss lines (a power of two).
const MISS_MEMO_ENTRIES: usize = 16384;

/// The ops of the words a run of missed fetches fills in, decoded as a block
/// would be ([`Cpu::enter_miss_line`]): a pure function of `words`,
/// remembered per RAM offset.
#[derive(Clone, Copy)]
struct MissMemo {
    /// RAM offset of the first word; `u32::MAX` for an empty entry.
    offset: u32,
    /// Words decoded: the hit word before the missed ones when `lead`, then
    /// the missed ones, as many as a run can take.
    count: u8,
    /// Ops decoded from them; none when the first cannot start a block.
    len: u8,
    /// A hit word (the last of its line) comes before the missed ones.
    lead: u8,
    /// The RAM pages of the words after the lead when the memo was found to
    /// hold them: while the pages are as stamped, they have not changed.
    stamp: RamStamp,
    words: [u32; RUN_WORDS],
    ops: [DecodedOp; RUN_WORDS],
}

impl MissMemo {
    const EMPTY: Self = Self {
        offset: u32::MAX,
        count: 0,
        len: 0,
        lead: 0,
        stamp: RamStamp::EMPTY,
        words: [0; RUN_WORDS],
        ops: [DecodedOp {
            word: 0,
            class: OpClass::Alu,
            flags: 0,
            rs: 0,
            rt: 0,
            handler: 0,
        }; RUN_WORDS],
    };

    /// Decode `words` by the block builder's rules: a branch takes its delay
    /// slot with it and ends the block, a terminator ends it, and a branch
    /// without its slot among the words is left out.
    #[inline(never)]
    fn decode(offset: u32, lead: usize, stamp: RamStamp, words: &[u32]) -> Self {
        let mut memo = Self::EMPTY;
        memo.offset = offset;
        memo.lead = lead as u8;
        memo.stamp = stamp;
        memo.count = words.len() as u8;
        memo.words[..words.len()].copy_from_slice(words);
        let ops = &mut memo.ops;
        let mut len = 0;
        for (i, &word) in words.iter().enumerate() {
            let Some(class) = classify(word) else { break };
            if class == OpClass::Branch {
                let Some(&slot) = words.get(i + 1) else { break };
                let Some(slot_class) = classify(slot) else {
                    break;
                };
                if slot_class == OpClass::Branch {
                    break;
                }
                ops[len] = decoded(word, class, 0);
                ops[len + 1] = decoded(slot, slot_class, op_flags::DELAY_SLOT);
                len += 2;
                break;
            }
            ops[len] = decoded(word, class, 0);
            len += 1;
            if class == OpClass::Terminator {
                break;
            }
        }
        if len != 0 {
            ops[len - 1].flags |= op_flags::LAST;
            for i in 1..len {
                if ops[i].class == OpClass::GteCommand {
                    ops[i - 1].flags |= op_flags::NEXT_GTE;
                }
            }
        }
        memo.len = len as u8;
        memo
    }
}

/// Decoded blocks, indexed by the physical word they start at.
#[derive(Default)]
pub struct BlockCache {
    /// The native tier, if one is installed ([`Cpu::set_block_compiler`]).
    compiler: Option<Box<dyn BlockCompiler>>,
    /// Per RAM word: block index plus one, zero for none. Allocated on
    /// first use (zeroed pages cost nothing until touched).
    slots: Vec<u32>,
    blocks: Vec<Block>,
    /// Blocks built (or rebuilt) since creation. Diagnostic.
    pub built: u64,
    /// Changes to which block a slot holds (builds and clears): compiled
    /// code linked to a block at one count is still linked to it while
    /// this and the I-cache epoch are unchanged.
    link_gen: u64,
    /// Block index plus one of the scratch block ([`Cpu::enter_miss_line`]),
    /// zero until it is first needed. It is in no slot, so no PC finds it.
    scratch: u32,
    /// The op of the scratch block whose fetch is a miss still to make, the
    /// first of the line (the batch loop makes it, [`Cpu::fetch_miss`]).
    /// While there is one the scratch block cannot be resumed from the
    /// cursor: the missed word would be taken for a hit.
    pub(super) miss_op: Option<u32>,
    /// `miss_op` is the fetch of a line after the first of a run, not
    /// vouched for yet ([`Cpu::run_current`]).
    pub(super) miss_later: bool,
    /// Decoded miss lines ([`Cpu::enter_miss_line`]); allocated on first use.
    miss_memo: Vec<MissMemo>,
    /// The last batch of the native tier's loop ended at the hard clock
    /// limit, so the next one, started at once, would end there too
    /// ([`Cpu::run`] goes on with a single step instead).
    pub(super) ended_at_limit: bool,
}

impl BlockCache {
    /// The block at `index`.
    #[inline(always)]
    pub fn block(&self, index: u32) -> &Block {
        &self.blocks[index as usize]
    }

    /// Drop every block.
    pub fn clear(&mut self) {
        self.slots = Vec::new();
        self.blocks.clear();
        self.scratch = 0;
        self.link_gen += 1;
    }

    /// Number of blocks held.
    pub fn len(&self) -> usize {
        self.blocks.len()
    }

    /// Whether no block is held.
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }
}

/// Access for a second tier over the block cache (the recompiler). Hidden
/// from the docs: an interface between two parts of the emulator, not an
/// API.
impl Cpu {
    /// The current block starting at `pc`, found, validated against the
    /// I-cache and built as needed (see the module docs); `None` when no
    /// block can start there. Does not enter it.
    #[doc(hidden)]
    pub fn block_find(&mut self, bus: &Bus, pc: u32) -> Option<u32> {
        let cursor = self.cursor;
        let found = self.enter_block(bus, pc).then(|| self.cursor.block - 1);
        self.cursor = cursor;
        found
    }

    /// Block `index` (from [`Cpu::block_find`]).
    #[doc(hidden)]
    pub fn block_get(&self, index: u32) -> &Block {
        self.blocks.block(index)
    }

    /// Set block `index`'s second-tier handle (see [`Block::native`]).
    #[doc(hidden)]
    pub fn block_set_native(&mut self, index: u32, native: usize) {
        self.blocks.blocks[index as usize].native = native;
    }

    /// See [`Cpu::block_ram_matches`].
    #[doc(hidden)]
    pub fn block_ram_check(&mut self, bus: &Bus, index: u32) -> bool {
        self.block_ram_matches(bus, index as usize)
    }

    /// Install (or remove) the native tier. Blocks already decoded lose
    /// their native code, so compiled code from an earlier compiler is
    /// never entered again.
    #[doc(hidden)]
    pub fn set_block_compiler(&mut self, compiler: Option<Box<dyn BlockCompiler>>) {
        self.blocks.compiler = compiler;
        for block in &mut self.blocks.blocks {
            block.native = 0;
        }
    }

    /// Whether a native tier is installed.
    #[doc(hidden)]
    pub fn has_block_compiler(&self) -> bool {
        self.blocks.compiler.is_some()
    }
}

impl Cpu {
    /// Whether a fetch at the current PC would be a cache hit with nothing
    /// but a streaming line fill to account ([`Cpu::block_fetch`]), the
    /// precondition for running from a block: the block cache is on, no
    /// profiler wants per-fetch data, the PC is not in a branch delay slot,
    /// and the cache is enabled and not isolated. (No limit oracle is
    /// configured either; callers check that.)
    #[inline(always)]
    pub(super) fn block_entry_ok(&self) -> bool {
        self.block_cache_enabled
            && !self.cpu_cycle_profile_enabled
            && !self.instruction_class_profile_enabled
            && !self.instruction_cache_event_profile_enabled
            && self.pending_pc.is_none()
            && !self.branch_delay_next
            && self.cop0[12] & (1 << 16) == 0
            && self.cache_control & CACHE_CONTROL_IS1 != 0
    }

    /// The fetch of a block op at `pc`: a cache hit, which only has
    /// something to account while a line fill is still streaming in
    /// ([`Bus::streaming_fill_wait`]). Exactly what `fetch_instruction`
    /// does for a hit with no profiler or limit oracle.
    #[inline(always)]
    pub(super) fn block_fetch(bus: &mut Bus, pc: u32) {
        if bus.code_stream_idle() {
            bus.note_cached_fetch(true);
        } else {
            Self::block_fetch_streaming(bus, pc);
        }
        bus.add_zero_cycles();
    }

    #[cold]
    #[inline(never)]
    fn block_fetch_streaming(bus: &mut Bus, pc: u32) {
        let abandon = bus.streaming_fill_wait(memory::to_physical(pc));
        if abandon != 0 {
            bus.add_cycles(abandon);
        }
        bus.note_cached_fetch(abandon == 0);
    }

    /// A batched step's fetch while a line fill is still streaming in: the
    /// wait reads and moves the clock. `false`, having only settled the
    /// clock, when the wait would leave the quiet span: the step is then
    /// left to the interpreter.
    #[cold]
    #[inline(never)]
    fn batch_fetch_streaming(bus: &mut Bus, pc: u32, issue: &mut u64, limit: u64) -> bool {
        let now = bus.cycles() + *issue;
        let Some(wait) = bus.streaming_fill_wait_bounded(memory::to_physical(pc), now, limit)
        else {
            bus.advance_quiet(*issue);
            *issue = 0;
            return false;
        };
        // The issue cycles and the wait are one advance: below the quiet
        // limit clock advances add up.
        bus.advance_quiet(*issue + u64::from(wait));
        *issue = 0;
        bus.note_cached_fetch(wait == 0);
        bus.add_zero_cycles();
        true
    }

    /// [`Cpu::batch_fetch_streaming`] for a batch that keeps its issue cycles
    /// unapplied (`issue`): the wait joins them instead of moving the clock
    /// at once. Below the quiet limit, which the bounded wait checks the
    /// fetch stays under, clock advances add up, and the zero advance the
    /// settled version ends with does nothing there (the GPU's quiet span
    /// outlasts the limit). `false` (the issue cycles applied, the op left to
    /// the interpreter) when the wait would leave the span.
    #[inline(never)]
    pub(in crate::cpu) fn batch_fetch_streaming_deferred(
        bus: &mut Bus,
        pc: u32,
        issue: &mut u64,
        limit: u64,
    ) -> bool {
        let now = bus.cycles() + *issue;
        let Some(wait) = bus.streaming_fill_wait_bounded(memory::to_physical(pc), now, limit)
        else {
            bus.advance_quiet(*issue);
            *issue = 0;
            return false;
        };
        *issue += u64::from(wait);
        bus.note_cached_fetch(wait == 0);
        true
    }

    /// Find (building if needed) a current block starting at `pc` and point
    /// the cursor at its first op. `false` when no block can start there.
    #[inline(never)]
    pub(super) fn enter_block(&mut self, bus: &Bus, pc: u32) -> bool {
        if pc & 3 != 0 || pc >= 0xa000_0000 {
            return false;
        }
        let phys = memory::to_physical(pc);
        if phys >= memory::ram::MIRROR_END {
            return false;
        }
        // The HLE kernel area: the interpreter looks for its hooks (the
        // A0/B0/C0 vectors, the exception-return stub, trap words in RAM)
        // before every fetch there. A block never starts on a hook nor holds
        // a trap word (`build_block`), and is entered only while RAM holds
        // its words, so no hook can hide under one of its ops.
        let kernel = bus.hle_bios_enabled && phys < 0x1_0000;
        if kernel && hle_hook(phys) {
            return false;
        }
        let slot = ((phys % RAM_BYTES) >> 2) as usize;
        if self.blocks.slots.is_empty() {
            self.blocks.slots = vec![0; (RAM_BYTES / 4) as usize];
        }
        let id = self.blocks.slots[slot];
        let index = if id != 0 && {
            let block = &mut self.blocks.blocks[id as usize - 1];
            block.vaddr == pc
                && block.current(&self.instruction_cache)
                && !(block.short && self.instruction_cache.hit(phys.wrapping_add(4)).is_some())
        } {
            id - 1
        } else {
            // A first word that is not a hit (evicted, not yet refilled)
            // cannot start a block now; keep whatever the slot holds for
            // when the line comes back, rather than decoding nothing.
            if self.instruction_cache.hit(phys).is_none() {
                return false;
            }
            let reuse = (id != 0).then(|| id - 1);
            match self.build_block(bus, pc, reuse) {
                Some(index) => {
                    self.blocks.slots[slot] = index + 1;
                    index
                }
                None => return false,
            }
        };
        if kernel && !self.block_ram_matches(bus, index as usize) {
            return false;
        }
        let block = &mut self.blocks.blocks[index as usize];
        block.hits = block.hits.wrapping_add(1);
        self.cursor = Cursor {
            block: index + 1,
            op: 0,
            pc,
            cache_control: self.cache_control,
        };
        true
    }

    /// Point the cursor at a scratch block holding the words a fetch is
    /// about to fill the I-cache with, for [`Cpu::run_tiered`] to run from,
    /// and return the index of the op whose fetch is the miss (that op's
    /// fetch has not happened: the caller makes it, [`Cpu::fetch_miss`],
    /// before the op runs). Only for a missed fetch the batch loop can run
    /// ([`Cpu::block_entry_ok`] is the caller's to check; main RAM outside
    /// the HLE kernel area, an executable first word that is not a
    /// terminator); `None`, changing nothing, otherwise.
    ///
    /// A miss fills the cache line from main RAM, from the requested word to
    /// the end of the fill ([`InstructionCache::miss_fill_end`]), so the words
    /// that will run are exactly those in RAM now, and are hits behind a
    /// streaming fill after the first, as in any block. The block is valid
    /// only for the stretch from here to its last op: it is never found by a
    /// PC, and its words are the cache's, whatever RAM holds later.
    ///
    /// Straight-line code that misses line after line is one block: while
    /// the fill reaches the end of the line, the following lines that are not
    /// cached either (at most [`RUN_EXTRA_LINES`] of them) join it, each with
    /// its own miss to make where it starts ([`BlockCache::miss_op`]). Nothing
    /// before such a miss can change whether it is one, only the words it will
    /// fill, which the RAM pages' write counts vouch for
    /// ([`Block::run_stamp`], [`Cpu::run_current`]).
    ///
    /// With `edge`, the PC is instead a hit on the last word of its line
    /// followed by a line that is not cached: a block there would be one op
    /// (a branch cannot take its delay slot from the other line), so the
    /// scratch block takes that op and the missed line after it, and the miss
    /// is op 1.
    ///
    /// [`InstructionCache::miss_fill_end`]: super::icache::InstructionCache::miss_fill_end
    #[inline(never)]
    pub(super) fn enter_miss_line(&mut self, bus: &Bus, edge: bool) -> Option<u32> {
        let pc = self.pc;
        if pc & 3 != 0 || pc >= 0xa000_0000 || self.fetch_glitch.is_some() {
            return None;
        }
        let phys = memory::to_physical(pc);
        if phys >= memory::ram::MIRROR_END || (bus.hle_bios_enabled && phys < 0x1_0000) {
            return None;
        }
        let (miss_phys, lead, hit_word) = if edge {
            if phys & 0xc != 0xc {
                return None;
            }
            let word = self.instruction_cache.hit(phys)?;
            let next = phys + 4;
            if next >= memory::ram::MIRROR_END || self.instruction_cache.hit(next).is_some() {
                return None;
            }
            (next, 1, word)
        } else {
            if self.instruction_cache.hit(phys).is_some() {
                return None;
            }
            (phys, 0, 0)
        };
        let iblksz =
            ((self.cache_control & CACHE_CONTROL_IBLKSZ_MASK) >> CACHE_CONTROL_IBLKSZ_SHIFT) as u8;
        let first = ((miss_phys >> 2) & 3) as usize;
        let first_end = self.instruction_cache.miss_fill_end(miss_phys, iblksz);
        let miss_offset = (miss_phys % RAM_BYTES) as usize;
        // The words in RAM from the missed one, as far as a run can take, and
        // how many of them this miss runs: the rest of the line, then the
        // lines after it that are also missed (when the fill reaches the end
        // of its line and fills whole lines).
        let line_end = (miss_offset & !0xf) + 0x10;
        let room = (RAM_BYTES as usize - miss_offset) / 4;
        let wanted = (4 - first) + 4 * RUN_EXTRA_LINES;
        let count = lead + wanted.min(room);
        let mut usable = lead + (first_end - first);
        if first_end == 4 && iblksz != 0 {
            let mut next_line = (miss_phys & !0xf) + 0x10;
            let mut offset = line_end;
            while usable + 4 <= count
                && offset + 0x10 <= RAM_BYTES as usize
                && self.instruction_cache.hit(next_line).is_none()
            {
                usable += 4;
                next_line += 0x10;
                offset += 0x10;
            }
        }
        let offset = phys % RAM_BYTES;
        // The decoding is a function of the words, and the same lines come
        // round again and again in code that does not fit the cache. The
        // words are known to be as decoded while their RAM pages have not
        // been written since.
        if self.blocks.miss_memo.is_empty() {
            self.blocks.miss_memo = vec![MissMemo::EMPTY; MISS_MEMO_ENTRIES];
        }
        let slot = (((offset >> 2) ^ (offset >> 16)) as usize ^ lead) & (MISS_MEMO_ENTRIES - 1);
        let memo = &mut self.blocks.miss_memo[slot];
        let stamp = bus.ram_stamp(miss_offset, 4 * (count - lead));
        if memo.offset != offset
            || memo.count as usize != count
            || memo.lead as usize != lead
            || memo.stamp != stamp
            || (lead != 0 && memo.words[0] != hit_word)
        {
            let mut words = [0u32; RUN_WORDS];
            words[0] = hit_word;
            for (i, word) in words[lead..count].iter_mut().enumerate() {
                *word = bus.ram_word(miss_offset + 4 * i);
            }
            if memo.offset == offset
                && memo.count as usize == count
                && memo.lead as usize == lead
                && memo.words[..count] == words[..count]
            {
                // Some other word of the pages was written.
                memo.stamp = stamp;
            } else {
                *memo = MissMemo::decode(offset, lead, stamp, &words[..count]);
            }
        }
        // The ops of the words this run takes: a branch whose delay slot
        // is not among them is left out, and the last op ends the block.
        let decoded_len = memo.len as usize;
        let mut len = decoded_len.min(usable);
        if len < decoded_len && len > 0 && memo.ops[len - 1].class == OpClass::Branch {
            len -= 1;
        }
        // The first op must be one the loop can run, and with `edge` the
        // missed word must have made it into the block. A store before the
        // miss could write the words the line is about to be filled with,
        // after they were read here: that op is left to the block path.
        if len <= lead
            || memo.ops[0].class == OpClass::Terminator
            || (edge && memo.ops[0].class == OpClass::Store)
        {
            return None;
        }
        let index = match self.blocks.scratch {
            0 => {
                self.blocks.blocks.push(Block::new(RUN_WORDS));
                self.blocks.scratch = self.blocks.blocks.len() as u32;
                self.blocks.blocks.len() - 1
            }
            id => id as usize - 1,
        };
        let after = pc.wrapping_add(4 * len as u32);
        let block = &mut self.blocks.blocks[index];
        block.vaddr = pc;
        debug_assert!(block.ops.capacity() >= len);
        // SAFETY: the scratch block was made with room for `RUN_WORDS` ops,
        // `len` of them are initialised in the memo, and the copy fills them
        // before the length takes them in.
        unsafe {
            std::ptr::copy_nonoverlapping(memo.ops.as_ptr(), block.ops.as_mut_ptr(), len);
            block.ops.set_len(len);
        }
        if len < decoded_len {
            // Cut short: the op before the cut is the last, and what follows
            // it is no longer a block's own.
            let last = &mut block.ops[len - 1];
            last.flags = (last.flags | op_flags::LAST) & !op_flags::NEXT_GTE;
        }
        block.native = 0;
        block.hits = 0;
        // The words after a leading hit were read from RAM just now; the
        // hit word is the cache's, which RAM may no longer match.
        block.ram_matches = lead == 0 || bus.ram_word(offset as usize) == hit_word;
        block.after_is_gte = bus.peek_is_gte_command(after);
        block.ram_stamp = bus.ram_stamp(offset as usize, 4 * len + 4);
        block.run_stamp = block.ram_stamp;
        block.kernel = false;
        self.blocks.miss_op = Some(lead as u32);
        self.blocks.miss_later = false;
        self.cursor = Cursor {
            block: index as u32 + 1,
            op: 0,
            pc,
            cache_control: self.cache_control,
        };
        Some(lead as u32)
    }

    /// Whether the scratch block `index` of a run of missed lines
    /// ([`Cpu::enter_miss_line`]) still has the words the RAM holds: its
    /// pages have not been written since it was made.
    #[inline(always)]
    pub(super) fn run_current(&self, bus: &Bus, index: usize) -> bool {
        let block = &self.blocks.blocks[index];
        let offset = (memory::to_physical(block.vaddr) % RAM_BYTES) as usize;
        bus.ram_stamp(offset, 4 * block.ops.len() + 4) == block.run_stamp
    }

    /// Whether main RAM holds exactly block `index`'s words, from a stamp
    /// of the RAM pages taken when last compared (compared again only after
    /// a write to those pages). While it does, the GTE interrupt hazard's
    /// look at "the next instruction in RAM" can use the decoded words
    /// ([`op_flags::NEXT_GTE`], [`Block::after_is_gte`]).
    #[inline(always)]
    pub(super) fn block_ram_matches(&mut self, bus: &Bus, index: usize) -> bool {
        let block = &mut self.blocks.blocks[index];
        let offset = (memory::to_physical(block.vaddr) % RAM_BYTES) as usize;
        let stamp = bus.ram_stamp(offset, 4 * block.ops.len() + 4);
        debug_assert!(
            stamp != block.ram_stamp
                || block.ram_matches
                    == block
                        .ops
                        .iter()
                        .enumerate()
                        .all(|(i, op)| bus.ram_word(offset + 4 * i) == op.word),
            "RAM written without a page count at block {:08x}",
            block.vaddr
        );
        if stamp == block.ram_stamp {
            return block.ram_matches;
        }
        Self::block_ram_compare(block, bus, offset, stamp)
    }

    /// [`Cpu::block_ram_matches`] after the RAM pages of the block were
    /// written: compare the words again.
    #[cold]
    #[inline(never)]
    fn block_ram_compare(block: &mut Block, bus: &Bus, offset: usize, stamp: RamStamp) -> bool {
        block.ram_matches = block
            .ops
            .iter()
            .enumerate()
            .all(|(i, op)| bus.ram_word(offset + 4 * i) == op.word);
        let after = block.vaddr.wrapping_add(4 * block.ops.len() as u32);
        block.after_is_gte = bus.peek_is_gte_command(after);
        block.ram_stamp = stamp;
        block.ram_matches
    }

    /// Decode a block at `pc` from the I-cache into slot `reuse` (or a new
    /// slot). `None` when the word at `pc` is not a hit or not executable
    /// from a block.
    fn build_block(&mut self, bus: &Bus, pc: u32, reuse: Option<u32>) -> Option<u32> {
        let hle = bus.hle_bios_enabled;
        let base = memory::to_physical(pc);
        let mut block = match reuse {
            Some(index) => {
                let mut old =
                    std::mem::replace(&mut self.blocks.blocks[index as usize], Block::new(0));
                old.ops.clear();
                old.line_count = 0;
                old.native = 0;
                old.hits = 0;
                old.ram_stamp = RamStamp::default();
                old.exits = [(0, 0); 2];
                old
            }
            None => Block::new(16),
        };
        block.vaddr = pc;
        block.kernel = hle && base < 0x1_0000;
        // The word at `i`, when a fetch there is a cache hit inside the same
        // RAM mirror and outside the HLE kernel area.
        let word_at = |cpu: &Cpu, i: usize| -> Option<u32> {
            let phys = base.wrapping_add(4 * i as u32);
            if phys / RAM_BYTES != base / RAM_BYTES {
                return None;
            }
            let word = cpu.instruction_cache.hit(phys)?;
            if hle
                && phys < 0x1_0000
                && (hle_hook(phys)
                    || crate::hle_kernel::decode_trap(word).is_some()
                    || crate::hle_kernel::decode_trap(bus.ram_word(phys as usize)).is_some())
            {
                return None;
            }
            Some(word)
        };
        while block.ops.len() < MAX_BLOCK_OPS {
            let i = block.ops.len();
            let Some(word) = word_at(self, i) else { break };
            let Some(class) = classify(word) else { break };
            match class {
                OpClass::Branch => {
                    // A branch needs its delay slot in the same block, and a
                    // branch in a delay slot is left to the interpreter.
                    if i + 1 >= MAX_BLOCK_OPS {
                        break;
                    }
                    let Some(slot) = word_at(self, i + 1) else {
                        break;
                    };
                    let Some(slot_class) = classify(slot) else {
                        break;
                    };
                    if slot_class == OpClass::Branch {
                        break;
                    }
                    block.ops.push(decoded(word, class, 0));
                    block
                        .ops
                        .push(decoded(slot, slot_class, op_flags::DELAY_SLOT));
                    break;
                }
                OpClass::Terminator => {
                    block.ops.push(decoded(word, class, 0));
                    break;
                }
                _ => block.ops.push(decoded(word, class, 0)),
            }
        }
        if block.ops.is_empty() {
            // Keep the slot for a later build, matching no PC meanwhile.
            block.vaddr = 1;
            if let Some(index) = reuse {
                self.blocks.blocks[index as usize] = block;
            }
            return None;
        }
        if let Some(last) = block.ops.last_mut() {
            last.flags |= op_flags::LAST;
        }
        for i in 1..block.ops.len() {
            if block.ops[i].class == OpClass::GteCommand {
                block.ops[i - 1].flags |= op_flags::NEXT_GTE;
            }
        }
        let first_line = base & !0xf;
        let last_line = base.wrapping_add(4 * (block.ops.len() as u32 - 1)) & !0xf;
        let mut line = first_line;
        loop {
            block.lines[block.line_count as usize] =
                (line, self.instruction_cache.generation(line));
            block.line_count += 1;
            if line == last_line {
                break;
            }
            line += 0x10;
        }
        block.short = block.ops.len() == 1
            && !matches!(block.ops[0].class, OpClass::Terminator | OpClass::Branch)
            && self.instruction_cache.hit(base.wrapping_add(4)).is_none();
        block.checked_epoch = self.instruction_cache.epoch();
        self.blocks.built += 1;
        self.blocks.link_gen += 1;
        Some(match reuse {
            Some(index) => {
                self.blocks.blocks[index as usize] = block;
                index
            }
            None => {
                self.blocks.blocks.push(block);
                self.blocks.blocks.len() as u32 - 1
            }
        })
    }
}

impl Cpu {
    /// Execute a CPU load or store (primary opcodes `0x20..=0x2E`) to `addr`
    /// (already checked by [`access_kind`]): plain loads and word stores to
    /// main RAM directly (see [`Bus::cpu_ram_load`], [`Bus::cpu_ram_store32`]),
    /// everything else through its `op_*` function.
    #[allow(dead_code)] // the native tier (`cpu/block/tier.rs`) runs ops through these
    #[inline(always)]
    fn execute_memory_op(&mut self, op: DecodedOp, addr: u32, bus: &mut Bus) {
        let instr = op.word;
        if memory::to_physical(addr) < memory::ram::MIRROR_END {
            let value = match instr >> 26 {
                0x20 => Some(bus.cpu_ram_load(addr, 1) as u8 as i8 as i32 as u32),
                0x24 => Some(bus.cpu_ram_load(addr, 1)),
                0x21 => Some(bus.cpu_ram_load(addr, 2) as u16 as i16 as i32 as u32),
                0x25 => Some(bus.cpu_ram_load(addr, 2)),
                0x23 => Some(bus.cpu_ram_load(addr, 4)),
                _ => None,
            };
            if let Some(value) = value {
                if op.rt != 0 {
                    self.pending_load = Some((op.rt, value));
                }
                return;
            }
            if instr >> 26 == 0x2b {
                bus.cpu_ram_store32(addr, self.gpr(op.rt));
                return;
            }
        }
        let _ = match instr >> 26 {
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
            _ => unreachable!("not a CPU load or store: {instr:08x}"),
        };
    }

    /// Execute an [`OpClass::Alu`] or [`OpClass::Branch`] word: the same
    /// `op_*` functions [`Cpu::execute`] dispatches to, none of which can
    /// fail or touch the bus.
    #[allow(dead_code)]
    #[inline(always)]
    fn execute_register_op(&mut self, op: DecodedOp, pc: u32) {
        let instr = op.word;
        let _ = match op.handler {
            0x40 => self.op_sll(instr),
            0x42 => self.op_srl(instr),
            0x43 => self.op_sra(instr),
            0x44 => self.op_sllv(instr),
            0x46 => self.op_srlv(instr),
            0x47 => self.op_srav(instr),
            0x48 => self.op_jr(instr, pc),
            0x49 => self.op_jalr(instr, pc),
            0x61 => self.op_addu(instr),
            0x63 => self.op_subu(instr),
            0x64 => self.op_and(instr),
            0x65 => self.op_or(instr),
            0x66 => self.op_xor(instr),
            0x67 => self.op_nor(instr),
            0x6a => self.op_slt(instr),
            0x6b => self.op_sltu(instr),
            0x01 => self.dispatch_regimm(instr, pc),
            0x02 => self.op_j(instr, pc),
            0x03 => self.op_jal(instr, pc),
            0x04 => self.op_beq(instr, pc),
            0x05 => self.op_bne(instr, pc),
            0x06 => self.op_blez(instr, pc),
            0x07 => self.op_bgtz(instr, pc),
            0x09 => self.op_addiu(instr),
            0x0a => self.op_slti(instr),
            0x0b => self.op_sltiu(instr),
            0x0c => self.op_andi(instr),
            0x0d => self.op_ori(instr),
            0x0e => self.op_xori(instr),
            0x0f => self.op_lui(instr),
            _ => unreachable!("not a register-only op: {instr:08x}"),
        };
    }
}

/// One step of a [`Cpu::batch_simple`] op on the batch state, given as
/// places (locals or fields; see [`Batch`]): the issue cycle or the load
/// shadow, the load delay, the op itself (`$addr` is a memory op's
/// address), the shadow a RAM load starts. `$pc` is the op's PC; the caller
/// moves it on.
macro_rules! batch_step {
    (
        $cpu:ident,
        $bus:ident,
        $op:ident,
        $addr:expr,
        $now:expr,
        $pend_reg:expr,
        $pend_value:expr,
        $shadow:expr,
        $taken:expr,
        $ram_ok:expr,
        $block_ram:expr,
        $fetch_hit:expr,
        $after_branch:expr,
        $done:expr,
        $pc:expr,
        $with_memory:expr
    ) => {{
        let op: DecodedOp = $op;
        let memory = op.flags & op_flags::TOUCHES_BUS != 0;
        // `hides_in_load_shadow`, on the state here.
        let mut hidden = false;
        if let Some((position, register)) = $shadow.as_mut() {
            *position += 1;
            let reads_loaded = *register != 0 && (op.rs == *register || op.rt == *register);
            if memory || reads_loaded || !$fetch_hit || *position > 6 {
                $shadow = None;
            } else {
                hidden = *position > 2;
            }
        }
        if !hidden {
            $now += u64::from(cycle_cost(op.word));
        }
        let commit_value = $pend_value;
        let mut commit_reg = $pend_reg;
        $pend_reg = 0;
        let word = op.word;
        let pc: u32 = $pc;
        let rs_index = (op.rs & 0x1f) as usize;
        let rs = $cpu.gprs[rs_index];
        let rt = $cpu.gprs[(op.rt & 0x1f) as usize];
        let rd = (word >> 11) & 0x1f;
        let imm = (word as i16) as i32 as u32;
        // `set_gpr`: a write squashes the commit of a load to the same
        // register.
        macro_rules! set {
            ($reg: expr,$value: expr) => {{
                let reg = $reg as u8 & 0x1f;
                let value: u32 = $value;
                $cpu.gprs[reg as usize] = value;
                $cpu.gprs[0] = 0;
                if reg == commit_reg {
                    commit_reg = 0;
                }
            }};
        }
        match op.handler {
            0x40 => set!(rd, rt << ((word >> 6) & 0x1f)),
            0x42 => set!(rd, rt >> ((word >> 6) & 0x1f)),
            0x43 => set!(rd, ((rt as i32) >> ((word >> 6) & 0x1f)) as u32),
            0x44 => set!(rd, rt << (rs & 0x1f)),
            0x46 => set!(rd, rt >> (rs & 0x1f)),
            0x47 => set!(rd, ((rt as i32) >> (rs & 0x1f)) as u32),
            0x48 => $taken = Some(rs),
            0x49 => {
                set!(rd, pc.wrapping_add(8));
                $taken = Some(rs);
            }
            0x61 => set!(rd, rs.wrapping_add(rt)),
            0x63 => set!(rd, rs.wrapping_sub(rt)),
            0x64 => set!(rd, rs & rt),
            0x65 => set!(rd, rs | rt),
            0x66 => set!(rd, rs ^ rt),
            0x67 => set!(rd, !(rs | rt)),
            0x6a => set!(rd, ((rs as i32) < (rt as i32)) as u32),
            0x6b => set!(rd, (rs < rt) as u32),
            0x01 => {
                // BLTZAL/BGEZAL link before reading `rs`.
                if op.rt & 0x10 != 0 {
                    set!(31, pc.wrapping_add(8));
                }
                let value = $cpu.gprs[rs_index] as i32;
                let branch = if op.rt & 1 != 0 {
                    value >= 0
                } else {
                    value < 0
                };
                if branch {
                    $taken = Some(branch_target(pc, word));
                }
            }
            0x02 => $taken = Some((pc.wrapping_add(4) & 0xf000_0000) | ((word & 0x03ff_ffff) << 2)),
            0x03 => {
                set!(31, pc.wrapping_add(8));
                $taken = Some((pc.wrapping_add(4) & 0xf000_0000) | ((word & 0x03ff_ffff) << 2));
            }
            0x04 => {
                if rs == rt {
                    $taken = Some(branch_target(pc, word));
                }
            }
            0x05 => {
                if rs != rt {
                    $taken = Some(branch_target(pc, word));
                }
            }
            0x06 => {
                if rs as i32 <= 0 {
                    $taken = Some(branch_target(pc, word));
                }
            }
            0x07 => {
                if rs as i32 > 0 {
                    $taken = Some(branch_target(pc, word));
                }
            }
            0x09 => set!(op.rt, rs.wrapping_add(imm)),
            0x0a => set!(op.rt, ((rs as i32) < (imm as i32)) as u32),
            0x0b => set!(op.rt, (rs < imm) as u32),
            0x0c => set!(op.rt, rs & (word & 0xffff)),
            0x0d => set!(op.rt, rs | (word & 0xffff)),
            0x0e => set!(op.rt, rs ^ (word & 0xffff)),
            0x0f => set!(op.rt, word << 16),
            // Plain loads from main RAM (`Bus::batch_ram_load`).
            0x20 | 0x21 | 0x23 | 0x24 | 0x25 if $with_memory => {
                let (value, stalls, shadowed) = $bus.batch_load_op($now, $addr, op.handler);
                $now += u64::from(stalls);
                if op.rt != 0 {
                    $pend_reg = op.rt;
                    $pend_value = value;
                }
                if shadowed {
                    $shadow = Some((0, op.rt));
                }
            }
            // Stores to main RAM (`Bus::batch_store_op`).
            _ if $with_memory => {
                let (stalls, lands) = $bus.batch_store_op($now, $addr, rt, op.handler, $block_ram);
                $now += u64::from(stalls);
                // RAM still matches the block unless the store landed on its
                // words (or the one after).
                if lands {
                    $ram_ok = false;
                }
            }
            _ => unreachable!("not a simple op"),
        }
        if commit_reg != 0 {
            $cpu.gprs[commit_reg as usize & 0x1f] = commit_value;
        }
        $done += 1;
        $after_branch = op.class == OpClass::Branch;
    }};
}

impl Cpu {
    /// Run from decoded blocks for as long as nothing but the CPU, RAM, the
    /// scratchpad and the clock can change, and return how many
    /// instructions retired (zero when the op at the PC cannot start such a
    /// stretch; the caller then steps once).
    ///
    /// This is the per-instruction interpreter with the bookkeeping that
    /// provably does nothing inside the stretch done once, chaining from
    /// block to block across branches:
    ///
    /// * every step's tick leaves the clock below [`Bus::quiet_limit`] (the
    ///   next scheduler event or SPU sample, and the end of any GPU span in
    ///   which advancing the clock only decays credit) and below
    ///   `until_cycle`, so a tick's drain and the SPU catch-up at the start
    ///   of a step do nothing, and clock advances add up.
    ///   Issue cycles are added up and applied before anything reads the
    ///   clock (a memory access, a multiply, the branch-boundary work);
    /// * loads and stores go to main RAM or the scratchpad only (checked
    ///   per access; else the stretch stops before the op), which touch no
    ///   device, interrupt or event;
    /// * the interrupt line sampled at the start of each step can only
    ///   change at the branch-boundary work, so it is sampled once per
    ///   stretch between boundaries and counted per step;
    /// * the GTE interrupt hazard is checked per step as in the
    ///   interpreter, and the stretch stops before any step where it would
    ///   sample;
    /// * after a taken branch's delay slot, the branch-boundary work
    ///   (kernel-call intercept, scheduler and CD drain, interrupt check)
    ///   runs exactly as in the interpreter; an interrupt ends the stretch.
    ///
    /// Callers must not need to look at the machine between these steps.
    #[inline(never)]
    pub(super) fn run_fast(&mut self, bus: &mut Bus, budget: u64, until_cycle: u64) -> u64 {
        if self.blocks.compiler.is_some() {
            return self.run_tiered(bus, budget, until_cycle);
        }
        if self.cursor.block == 0 || self.cursor.pc != self.pc {
            self.cursor.block = 0;
            if !(self.block_entry_ok() && self.enter_block(bus, self.pc)) {
                return 0;
            }
        }
        const IRQ_ENABLED: u32 = 0x401;
        let mut b = Batch {
            now: bus.cycles(),
            synced: bus.cycles(),
            limit: bus.quiet_limit().min(until_cycle),
            until_cycle,
            budget,
            done: 0,
            counted: 0,
            tick0: self.tick,
            pc: self.pc,
            at: self.cursor.op,
            block: self.cursor.block - 1,
            pend: self.pending_load.take().unwrap_or((0, 0)),
            shadow: self.load_shadow.take().map(|s| (s.position, s.register)),
            taken: self.pending_pc.take(),
            after_branch: self.branch_delay_next,
            slow_fetch: true,
            fetch_hit: true,
            irq_enabled: false,
            ram_ok: false,
            block_ram: (0, 0),
            post_op_until: bus.post_op_quiet_until(),
            irq_line: bus.irq_line(),
            watch: self.gte_irq_watch.take(),
            kernel: false,
        };
        'blocks: loop {
            b.irq_enabled = self.cop0[12] & IRQ_ENABLED == IRQ_ENABLED;
            // The hazard reads the next word from the block while RAM
            // matches it (see `Batch::ram_ok`).
            b.ram_ok = b.irq_enabled && self.block_ram_matches(bus, b.block as usize);
            let block = &self.blocks.blocks[b.block as usize];
            b.kernel = block.kernel;
            let after_is_gte = block.after_is_gte;
            let ops = block.ops.as_ptr();
            b.block_ram = (
                memory::to_physical(block.vaddr) % RAM_BYTES,
                4 * block.ops.len() as u32 + 4,
            );
            loop {
                if !b.slow_fetch {
                    self.batch_plain(bus, ops, &mut b);
                }
                // SAFETY: `at` indexes an op of this block (it stops at the
                // op flagged LAST), and nothing below touches the block cache
                // until the loop leaves this block.
                let op = unsafe { *ops.add(b.at as usize) };
                // Everything but a terminator runs here (see `batch_fallback`).
                if b.done >= b.budget || b.now + 1 >= b.limit || op.class == OpClass::Terminator {
                    break 'blocks;
                }
                let delay = op.flags & op_flags::DELAY_SLOT != 0;
                // The GTE interrupt hazard (`Cpu::gte_irq_hazard`): the step
                // takes the watch, and samples when it is watched or a GTE
                // command comes next. The sample's drain has nothing due
                // below `post_op_until` but the boundary record, and with the
                // line low it only sets the watch; anything else is left to
                // the interpreter.
                let watched = b.watch == Some(b.pc);
                let mut sample = None;
                if b.irq_enabled {
                    let next = if delay {
                        b.taken.unwrap_or(b.pc.wrapping_add(4))
                    } else {
                        b.pc.wrapping_add(4)
                    };
                    let next_gte = if delay || !b.ram_ok {
                        bus.peek_is_gte_command(next)
                    } else if op.flags & op_flags::LAST != 0 {
                        after_is_gte
                    } else {
                        op.flags & op_flags::NEXT_GTE != 0
                    };
                    if next_gte || watched {
                        if b.now >= b.post_op_until || b.now >= b.limit || b.irq_line {
                            break 'blocks;
                        }
                        sample = Some((b.now, next_gte.then_some(next)));
                    }
                }
                let memory = op.flags & op_flags::TOUCHES_BUS != 0;
                let mut addr = 0;
                let mut access = BatchAccess::Ram;
                if memory {
                    addr = self.gprs[(op.rs & 0x1f) as usize]
                        .wrapping_add((op.word as i16) as i32 as u32);
                    access = batch_access_kind(op.word, addr);
                    if access == BatchAccess::Unsafe {
                        break 'blocks;
                    }
                }
                // -- the step, as `execute_one_inner` + `execute_fetched` --
                if b.slow_fetch && !Self::batch_slow_fetch(bus, &mut b) {
                    break 'blocks;
                }
                // A store cannot become visible before a DMA fetch that
                // falls in its write-buffer or refresh wait. Execute crossing
                // stores through the already-fetched fallback: leaving here
                // would fetch again after a streaming refill already advanced.
                let simple = Self::batch_simple(op, access)
                    && (op.class != OpClass::Store
                        || bus.batch_ram_store_fits(b.now + 1, addr, b.limit));
                b.watch = None;
                if let Some((at_cycle, watch)) = sample {
                    bus.record_post_op(at_cycle);
                    b.watch = watch;
                }
                let branch_after_this = if delay { b.taken.take() } else { None };
                if simple {
                    batch_step!(
                        self,
                        bus,
                        op,
                        addr,
                        b.now,
                        b.pend.0,
                        b.pend.1,
                        b.shadow,
                        b.taken,
                        b.ram_ok,
                        b.block_ram,
                        b.fetch_hit,
                        b.after_branch,
                        b.done,
                        b.pc,
                        true
                    );
                } else {
                    let trapped = self.batch_fallback(bus, &mut b, op);
                    if trapped {
                        // The op trapped (overflow, coprocessor unusable):
                        // the PC is the exception vector. In the delay slot of
                        // a taken branch the interpreter still does the
                        // branch-boundary work there (drain, interrupt check).
                        self.cursor.block = 0;
                        if branch_after_this.is_some() {
                            let vector = b.pc;
                            self.batch_boundary(bus, &mut b, vector, true);
                        }
                        break 'blocks;
                    }
                }
                let device = access == BatchAccess::Device;
                if let Some(target) = branch_after_this {
                    // Taken branch: the branch-boundary work. After no device
                    // access, with the clock still in the quiet span (so the
                    // deferred clock advance stays additive), nothing due, the
                    // interrupt line low and no kernel-call
                    // intercept possible (the target is past the first
                    // 64 KiB of its RAM mirror), it only records the boundary
                    // (see `batch_boundary`).
                    if !device
                        && b.now < b.post_op_until
                        && b.now < b.limit
                        && !b.irq_line
                        && target & 0x001f_0000 != 0
                    {
                        bus.record_post_op(b.now);
                        b.counted = b.done;
                        b.pc = target;
                        self.cursor.block = 0;
                        if !self.batch_enter(bus, &mut b) {
                            break 'blocks;
                        }
                    } else if !self.batch_boundary(bus, &mut b, target, device) {
                        break 'blocks;
                    }
                    continue 'blocks;
                }
                b.pc = b.pc.wrapping_add(4);
                // In the kernel area a store may have put a trap word under a
                // later op: enter again from here (`enter_block` checks).
                let kernel_store = b.kernel && memory && op.word >> 26 >= 0x28;
                if op.flags & op_flags::LAST != 0 || kernel_store {
                    self.cursor.block = 0;
                    if device || !self.batch_enter(bus, &mut b) {
                        break 'blocks;
                    }
                    continue 'blocks;
                }
                b.at += 1;
                if device {
                    break 'blocks;
                }
            }
        }
        bus.batch_settle(b.synced, b.now);
        self.pc = b.pc;
        if self.cursor.block != 0 {
            self.cursor.op = b.at;
            self.cursor.pc = b.pc;
        }
        self.tick = b.tick0 + b.done;
        self.pending_load = (b.pend.0 != 0).then_some(b.pend);
        self.load_shadow = b
            .shadow
            .map(|(position, register)| LoadShadow { position, register });
        self.pending_pc = b.taken;
        self.branch_delay_next = b.after_branch;
        self.gte_irq_watch = b.watch;
        let uncounted = b.done - b.counted;
        if uncounted != 0 && bus.external_interrupt_pending_quiet(uncounted) {
            self.irq_line_high_steps = self.irq_line_high_steps.saturating_add(uncounted);
        }
        b.done
    }

    /// Run the ops from `b.at` that need none of the checks around a step
    /// in [`Cpu::run_fast`], for as long as they last: not in a delay slot,
    /// not the last of the block, no GTE command next (while RAM matches
    /// the block; else every op is checked there), and register arithmetic,
    /// branches, or plain loads and stores to main RAM
    /// ([`Cpu::batch_simple`]). Stops at the first op that is none of
    /// these, or would pass the budget or the quiet limit.
    #[inline(never)]
    fn batch_plain(&mut self, bus: &mut Bus, ops: *const DecodedOp, st: &mut Batch) {
        if (st.irq_enabled && !st.ram_ok) || st.kernel || st.watch.is_some() {
            return;
        }
        let mask = op_flags::DELAY_SLOT
            | op_flags::LAST
            | op_flags::BATCH
            | if st.irq_enabled {
                op_flags::NEXT_GTE
            } else {
                0
            };
        // The state in plain locals (see `batch_step!`).
        let (limit, budget, block_ram) = (st.limit, st.budget, st.block_ram);
        let mut now = st.now;
        let mut done = st.done;
        let mut pc = st.pc;
        let mut at = st.at;
        let (mut pend_reg, mut pend_value) = st.pend;
        let mut shadow = st.shadow;
        let mut taken = st.taken;
        let mut after_branch = st.after_branch;
        let mut ram_ok = st.ram_ok;
        let fetch_hit = true;
        loop {
            // SAFETY: as in `run_fast`; the loop stops at the LAST op.
            let op = unsafe { *ops.add(at as usize) };
            if (op.flags ^ op_flags::BATCH) & mask != 0 || done >= budget || now + 1 >= limit {
                break;
            }
            let mut addr = 0;
            let mut access = BatchAccess::Ram;
            if op.flags & op_flags::TOUCHES_BUS != 0 {
                addr =
                    self.gprs[(op.rs & 0x1f) as usize].wrapping_add((op.word as i16) as i32 as u32);
                access = batch_access_kind(op.word, addr);
            }
            if !Self::batch_simple(op, access)
                || (op.class == OpClass::Store && !bus.batch_ram_store_fits(now + 1, addr, limit))
            {
                break;
            }
            batch_step!(
                self,
                bus,
                op,
                addr,
                now,
                pend_reg,
                pend_value,
                shadow,
                taken,
                ram_ok,
                block_ram,
                fetch_hit,
                after_branch,
                done,
                pc,
                true
            );
            pc = pc.wrapping_add(4);
            at += 1;
            if st.irq_enabled && !ram_ok {
                break;
            }
        }
        st.now = now;
        st.done = done;
        st.pc = pc;
        st.at = at;
        st.pend = (pend_reg, pend_value);
        st.shadow = shadow;
        st.taken = taken;
        st.after_branch = after_branch;
        st.ram_ok = ram_ok;
    }

    /// Whether `batch_step!` runs `op` (with its address checked as
    /// `access`): register arithmetic, branches, and plain loads and stores
    /// to main RAM.
    #[inline(always)]
    fn batch_simple(op: DecodedOp, access: BatchAccess) -> bool {
        match op.class {
            OpClass::Alu | OpClass::Branch => true,
            OpClass::Load | OpClass::Store => {
                access == BatchAccess::Ram
                    && matches!(
                        op.handler,
                        0x20 | 0x21 | 0x23 | 0x24 | 0x25 | 0x28 | 0x29 | 0x2b
                    )
            }
            _ => false,
        }
    }

    /// Enter the block at `b.pc` for [`Cpu::run_fast`]; `false` when none
    /// can start there.
    #[inline(never)]
    fn batch_enter(&mut self, bus: &Bus, b: &mut Batch) -> bool {
        let from = b.block as usize;
        let pc = b.pc;
        // The exits cache: a block last entered from here at this PC, if it
        // is still that block and current, is what `enter_block` would find.
        for (vaddr, id) in self.blocks.blocks[from].exits {
            if vaddr == pc && id != 0 {
                let block = &mut self.blocks.blocks[id as usize - 1];
                if block.vaddr == pc && !block.kernel && block.current(&self.instruction_cache) {
                    block.hits = block.hits.wrapping_add(1);
                    self.cursor = Cursor {
                        block: id,
                        op: 0,
                        pc,
                        cache_control: self.cache_control,
                    };
                    b.block = id - 1;
                    b.at = 0;
                    return true;
                }
            }
        }
        if !self.enter_block(bus, pc) {
            return false;
        }
        let id = self.cursor.block;
        let exits = &mut self.blocks.blocks[from].exits;
        if exits[0].0 != pc {
            exits[1] = exits[0];
        }
        exits[0] = (pc, id);
        b.block = id - 1;
        b.at = 0;
        true
    }

    /// A batched fetch that is not a plain hit already noted: note it, or
    /// wait on a streaming line fill ([`Cpu::batch_fetch_streaming`]).
    /// `false` when the op has to be left to the interpreter.
    #[cold]
    #[inline(never)]
    fn batch_slow_fetch(bus: &mut Bus, b: &mut Batch) -> bool {
        if bus.code_stream_idle() {
            bus.note_cached_fetch(true);
            b.slow_fetch = false;
            b.fetch_hit = true;
            return true;
        }
        bus.batch_settle(b.synced, b.now);
        let mut issue = 0;
        let fetched = Self::batch_fetch_streaming(bus, b.pc, &mut issue, b.limit);
        b.now = bus.cycles();
        b.synced = b.now;
        b.fetch_hit = bus.last_fetch_was_a_cache_hit();
        fetched
    }

    /// A step [`Cpu::run_fast`] does not run itself ([`Cpu::batch_simple`]),
    /// through the interpreter's `op_*`/`execute` on the step state in
    /// `self`, with the clock settled: loads and stores other than the plain
    /// ones to main RAM, multiply/divide, HI/LO and GTE moves, MFC0, the
    /// trapping adds. `true` when the op trapped: the PC is then the
    /// exception vector.
    #[cold]
    #[inline(never)]
    fn batch_fallback(&mut self, bus: &mut Bus, b: &mut Batch, op: DecodedOp) -> bool {
        bus.batch_settle(b.synced, b.now);
        let word = op.word;
        let memory = op.flags & op_flags::TOUCHES_BUS != 0;
        // The issue cycle and load shadow, as `batch_step`.
        let mut hidden = false;
        if let Some((position, register)) = b.shadow.as_mut() {
            *position += 1;
            let reads_loaded = *register != 0 && (op.rs == *register || op.rt == *register);
            if memory || reads_loaded || !b.fetch_hit || *position > 6 {
                b.shadow = None;
            } else {
                hidden = *position > 2;
            }
        }
        if !hidden {
            bus.advance_quiet(u64::from(cycle_cost(word)));
        }
        self.pc = b.pc;
        self.tick = b.tick0 + b.done;
        self.committing_load = (b.pend.0 != 0).then_some(b.pend);
        b.pend = (0, 0);
        self.branch_delay_next = false;
        let delay = op.flags & op_flags::DELAY_SLOT != 0;
        self.executing_in_branch_delay = delay;
        if memory {
            let _ = match word >> 26 {
                0x20 => self.op_lb(word, bus),
                0x21 => self.op_lh(word, bus),
                0x22 => self.op_lwl(word, bus),
                0x23 => self.op_lw(word, bus),
                0x24 => self.op_lbu(word, bus),
                0x25 => self.op_lhu(word, bus),
                0x26 => self.op_lwr(word, bus),
                0x28 => self.op_sb(word, bus),
                0x29 => self.op_sh(word, bus),
                0x2a => self.op_swl(word, bus),
                0x2b => self.op_sw(word, bus),
                0x2e => self.op_swr(word, bus),
                // LWC2/SWC2, through the GTE.
                _ => self.execute(word, b.pc, delay, bus),
            };
            if word >> 26 >= 0x28 {
                b.ram_ok = false;
            }
            if bus.take_ram_load_from_cached_code() {
                b.shadow = Some((0, op.rt));
            }
        } else {
            let _ = self.execute(word, b.pc, delay, bus);
        }
        // Device accesses here bypass execute_fetched. Capture the issuing PC
        // before a later single step can claim this store's conformance hit.
        #[cfg(feature = "conformance")]
        if bus.conformance_wants_pc() {
            bus.attribute_conformance(b.pc);
        }
        self.executing_in_branch_delay = false;
        b.now = bus.cycles();
        b.synced = b.now;
        b.pend = self.pending_load.take().unwrap_or((0, 0));
        if let Some((reg, value)) = self.committing_load.take() {
            self.gprs[reg as usize & 0x1f] = value;
            self.gprs[0] = 0;
        }
        b.done += 1;
        b.after_branch = false;
        // LWC2/SWC2 can trap too, when CU2 is disabled. Every fallback
        // instruction must retire at its exception vector before batching
        // any subsequent guest instruction.
        if let Some(vector) = self.pending_exception_pc.take() {
            b.pc = vector;
            return true;
        }
        false
    }

    /// The branch-boundary work after a taken branch's delay slot: settle
    /// the clock, count the interrupt line over the steps since it was last
    /// counted, the kernel-call intercept, the scheduler and CD drain (when
    /// anything is due), the interrupt check, then entering the target's
    /// block unless the delay slot touched a `device`. `false` when the
    /// batch ends here (an interrupt was taken: the PC is its vector).
    #[inline(never)]
    fn batch_boundary(&mut self, bus: &mut Bus, b: &mut Batch, target: u32, device: bool) -> bool {
        bus.batch_settle(b.synced, b.now);
        b.synced = b.now;
        self.pc = target;
        b.pc = target;
        let uncounted = b.done - b.counted;
        b.counted = b.done;
        if bus.external_interrupt_pending_quiet(uncounted) {
            self.irq_line_high_steps = self.irq_line_high_steps.saturating_add(uncounted);
        }
        self.cursor.block = 0;
        if !bus.post_op_quiet() {
            bus.drain_scheduler_events_post_op();
            b.limit = bus.quiet_limit().min(b.until_cycle);
            b.now = bus.cycles();
            b.synced = b.now;
            b.post_op_until = bus.post_op_quiet_until();
            b.irq_line = bus.irq_line();
        }
        if self.should_take_interrupt(bus) {
            self.should_take_interrupt_steps = self.should_take_interrupt_steps.saturating_add(1);
            self.enter_exception(ExceptionCode::Interrupt, self.pc, false);
            b.pc = self
                .pending_exception_pc
                .take()
                .expect("enter_exception staged a vector");
            return false;
        }
        !device && self.batch_enter(bus, b)
    }
}

/// The step state [`Cpu::run_fast`] runs on (see there), and the helpers it
/// calls out of line take.
#[derive(Clone, Copy)]
struct Batch {
    /// The clock. The bus clock was last advanced properly at `synced`; RAM
    /// accesses in between only set it ([`Bus::batch_settle`]).
    now: u64,
    synced: u64,
    /// Stop before a step that would reach this cycle ([`Bus::quiet_limit`]).
    limit: u64,
    until_cycle: u64,
    /// Steps retired, and `done` when the interrupt line was last counted.
    done: u64,
    counted: u64,
    /// `Cpu::tick` at the start.
    tick0: u64,
    pc: u32,
    /// Block index and op index of the next op.
    at: u32,
    block: u32,
    /// `Cpu::pending_load`, register 0 for none.
    pend: (u8, u32),
    /// `Cpu::load_shadow` as (position, register).
    shadow: Option<(u8, u8)>,
    /// `Cpu::pending_pc`.
    taken: Option<u32>,
    /// `Cpu::branch_delay_next`.
    after_branch: bool,
    budget: u64,
    /// Interrupts are enabled: the GTE hazard applies.
    irq_enabled: bool,
    /// Main RAM holds the current block's words and the one after
    /// ([`Cpu::block_ram_matches`], then no batched store to them), so the
    /// GTE hazard's look at the next word can use the decoded ones.
    ram_ok: bool,
    /// The current block's words and the one after, as (RAM offset, bytes).
    block_ram: (u32, u32),
    /// [`Bus::post_op_quiet_until`] and [`Bus::irq_line`], as of the start
    /// or the last full drain (nothing in a batch moves them otherwise).
    post_op_until: u64,
    irq_line: bool,
    /// `Cpu::gte_irq_watch`.
    watch: Option<u32>,
    /// The current block is in the HLE kernel area ([`Block::in_kernel`]).
    kernel: bool,
    /// The next fetch needs more than a plain hit: noting the hit once, or
    /// a streaming line fill (which only ends within a batch).
    slow_fetch: bool,
    /// What the last fetch noted (see `Bus::last_fetch_was_a_cache_hit`).
    fetch_hit: bool,
}

/// How a CPU load or store to `addr` fits in a batch.
#[allow(dead_code)]
enum Access {
    /// Main RAM (any segment) or the scratchpad (cached segments): touches
    /// no device, interrupt or event.
    Quiet,
    /// Any other address below KSEG2: a device, the BIOS or an expansion
    /// region. Runs through the full bus path; the batch ends after it.
    Device,
    /// Misaligned (an address error) or KSEG2 (cache control): left to the
    /// interpreter.
    Unsafe,
}

#[allow(dead_code)] // the native tier's batch loop
#[inline(always)]
fn access_kind(word: u32, addr: u32) -> Access {
    let aligned = match word >> 26 {
        0x23 | 0x2b => addr & 3 == 0,
        0x21 | 0x25 | 0x29 => addr & 1 == 0,
        _ => true,
    };
    if !aligned || addr >= 0xc000_0000 {
        return Access::Unsafe;
    }
    let phys = memory::to_physical(addr);
    if phys < memory::ram::MIRROR_END
        || (addr < 0xa000_0000
            && (memory::scratchpad::BASE
                ..memory::scratchpad::BASE + memory::scratchpad::SIZE as u32)
                .contains(&phys))
    {
        Access::Quiet
    } else {
        Access::Device
    }
}

/// How a CPU load or store to `addr` fits in [`Cpu::run_fast`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum BatchAccess {
    /// Main RAM (any segment): touches no device, interrupt or event.
    Ram,
    /// The scratchpad (cached segments): the same, through the `op_*`
    /// functions.
    Scratchpad,
    /// Any other address below KSEG2: a device, the BIOS or an expansion
    /// region. Runs through the full bus path; the batch ends after it.
    Device,
    /// Misaligned (an address error) or KSEG2 (cache control): left to the
    /// interpreter.
    Unsafe,
}

#[inline(always)]
fn batch_access_kind(word: u32, addr: u32) -> BatchAccess {
    let aligned = match word >> 26 {
        0x23 | 0x2b | 0x32 | 0x3a => addr & 3 == 0,
        0x21 | 0x25 | 0x29 => addr & 1 == 0,
        _ => true,
    };
    if !aligned || addr >= 0xc000_0000 {
        return BatchAccess::Unsafe;
    }
    let phys = memory::to_physical(addr);
    if phys < memory::ram::MIRROR_END {
        BatchAccess::Ram
    } else if addr < 0xa000_0000
        && (memory::scratchpad::BASE..memory::scratchpad::BASE + memory::scratchpad::SIZE as u32)
            .contains(&phys)
    {
        BatchAccess::Scratchpad
    } else {
        BatchAccess::Device
    }
}

/// Decode `word`, of class `class`, into the op a block keeps. `flags` is
/// what the position adds ([`op_flags::DELAY_SLOT`], which also keeps an
/// [`OpClass::Other`] op out of the batch loops). Branch-free: words come in
/// no order a predictor learns.
#[inline(always)]
fn decoded(word: u32, class: OpClass, flags: u8) -> DecodedOp {
    let op = word >> 26;
    // One bit per class (Alu, Branch, Load, Store, Other).
    let bit = |classes: u32| (classes >> class as u32) & 1 != 0;
    let uses_bus = op >= 0x20;
    // CPU loads and stores run in the batch loops; LWC2/SWC2 (above 0x2e)
    // go through the GTE.
    let batch = bit(0b00011)
        || (bit(0b01100) && op <= 0x2e)
        || (bit(0b10000) && flags & op_flags::DELAY_SLOT == 0);
    DecodedOp {
        word,
        class,
        flags: flags
            | if uses_bus { op_flags::TOUCHES_BUS } else { 0 }
            | if batch { op_flags::BATCH } else { 0 },
        rs: ((word >> 21) & 0x1f) as u8,
        rt: ((word >> 16) & 0x1f) as u8,
        handler: if op == 0 {
            0x40 | (word & 0x3f) as u8
        } else {
            op as u8
        },
    }
}

/// Whether `phys` is where the HLE BIOS takes over from the interpreter
/// before a fetch: the A0/B0/C0 vectors and the exception-return stub.
fn hle_hook(phys: u32) -> bool {
    matches!(phys, 0xa0 | 0xb0 | 0xc0)
        || phys == memory::to_physical(crate::hle_bios::EXCEPTION_RETURN_STUB)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(op: u32, rs: u32, rt: u32, rd: u32, sa: u32, funct: u32) -> u32 {
        (op << 26) | (rs << 21) | (rt << 16) | (rd << 11) | (sa << 6) | funct
    }

    fn i(op: u32, rs: u32, rt: u32, imm: i32) -> u32 {
        (op << 26) | (rs << 21) | (rt << 16) | (imm as u32 & 0xffff)
    }

    fn digest<T: serde::Serialize>(value: &T) -> Vec<u8> {
        postcard::to_allocvec(value).expect("serialise")
    }

    /// A machine running a loop of loads, stores, byte/half accesses,
    /// multiply, a call and return with work in both delay slots, and an
    /// overflow exception whose handler returns with RFE in a delay slot.
    fn machine(blocks: bool) -> (Cpu, Bus) {
        const T0: u32 = 8;
        const T1: u32 = 9;
        const T2: u32 = 10;
        const T3: u32 = 11;
        const T4: u32 = 12;
        const T5: u32 = 13;
        const K0: u32 = 26;
        const RA: u32 = 31;
        let program = [
            i(0x0f, 0, T0, 0x8002),            // 00 lui t0, 0x8002
            i(0x09, 0, T1, 300),               // 04 addiu t1, zero, 300
            i(0x23, T0, T2, 0),                // 08 loop: lw t2, 0(t0)
            r(0, T2, T1, T3, 0, 0x21),         // 0c addu t3, t2, t1
            i(0x2b, T0, T3, 4),                // 10 sw t3, 4(t0)
            i(0x20, T0, T4, 5),                // 14 lb t4, 5(t0)
            i(0x29, T0, T4, 8),                // 18 sh t4, 8(t0)
            r(0, T1, T3, 0, 0, 0x19),          // 1c multu t1, t3
            r(0, 0, 0, T5, 0, 0x12),           // 20 mflo t5
            (0x03 << 26) | (0x0001_0060 >> 2), // 24 jal sub
            r(0, 0, T5, T5, 1, 0x00),          // 28 sll t5, t5, 1 (delay)
            i(0x09, T1, T1, -1),               // 2c addiu t1, t1, -1
            i(0x05, T1, 0, -10),               // 30 bne t1, zero, loop
            i(0x09, T0, T0, 12),               // 34 addiu t0, t0, 12 (delay)
            i(0x0f, 0, T4, 0x7fff),            // 38 lui t4, 0x7fff
            i(0x0d, T4, T4, 0xffff),           // 3c ori t4, t4, 0xffff
            i(0x08, T4, T5, 1),                // 40 addi t5, t4, 1 (overflow)
            (0x02 << 26) | (0x0001_0000 >> 2), // 44 j start
            0,                                 // 48 nop
            0,
            0,
            0,
            0,
            0,
            r(0, T2, T5, T2, 0, 0x21), // 60 sub: addu t2, t2, t5
            r(0, RA, 0, 0, 0, 0x08),   // 64 jr ra
            r(0, T3, T2, T3, 0, 0x26), // 68 xor t3, t3, t2 (delay)
        ];
        let handler = [
            (0x10 << 26) | (K0 << 16) | (14 << 11), // mfc0 k0, epc
            0,                                      // nop (load delay)
            i(0x09, K0, K0, 4),                     // addiu k0, k0, 4
            r(0, K0, 0, 0, 0, 0x08),                // jr k0
            0x4200_0010,                            // rfe (delay)
        ];
        let bytes = |words: &[u32]| {
            words
                .iter()
                .flat_map(|w| w.to_le_bytes())
                .collect::<Vec<_>>()
        };
        let mut bus = Bus::new_without_bios();
        bus.load_exe_payload(0x8001_0000, &bytes(&program));
        bus.load_exe_payload(0x8000_0080, &bytes(&handler));
        let mut cpu = Cpu::new();
        cpu.set_block_cache_enabled(blocks);
        cpu.seed_from_exe(0x8001_0000, 0, Some(0x801f_ff00));
        (cpu, bus)
    }

    #[cfg(feature = "conformance")]
    #[test]
    fn batch_attributes_the_gpu_command_to_its_store() {
        use crate::conformance::Rule;
        use psx_hw::gpu::gp0;

        for dma in [false, true] {
            for blocks in [false, true] {
                let (mut cpu, mut bus) = machine(blocks);
                if dma {
                    let words = gp0::DRAW_DONE_SEQUENCE;
                    bus.write32(0x1000, (words.len() as u32) << 24 | 0x00ff_ffff);
                    for (index, word) in words.into_iter().enumerate() {
                        bus.write32(0x1004 + index as u32 * 4, word);
                    }
                    bus.write32(0x1f80_1814, 0x0400_0002); // DMA to GP0
                    bus.write32(0x1f80_10f0, 0x0765_4b21); // enable channel 2
                    bus.write32(0x1f80_10a0, 0x1000);
                    cpu.gprs[8] = 0x1f80_10a8;
                    cpu.gprs[9] = 0x0100_0401;
                } else {
                    cpu.gprs[8] = crate::gpu::GP0_ADDR;
                    cpu.gprs[9] = gp0::REQUEST_IRQ;
                }
                // Let a batch run past the store before returning to single steps.
                for n in 0..16 {
                    bus.write32(0x8001_0000 + n * 4, 0);
                }
                bus.write32(0x8001_0008, i(0x2b, 8, 9, 0));
                // Warm the code cache with a RAM store, then use the same SW for MMIO.
                let port = cpu.gprs[8];
                cpu.gprs[8] = 0x8002_0000;
                for _ in 0..16 {
                    cpu.step(&mut bus).unwrap();
                }
                cpu.pc = 0x8001_0000;
                cpu.gprs[8] = port;
                let (ran, result) = cpu.run(&mut bus, 16, u64::MAX, |_| false);
                result.unwrap();
                assert_eq!(ran, 16);
                bus.add_cycles(4096);
                let report = bus.conformance_report();
                let gpu = report
                    .findings
                    .iter()
                    .find(|f| f.rule == Rule::GpuIrqCommand)
                    .unwrap();
                assert_eq!(gpu.hits, if dma { 4 } else { 1 });
                assert_eq!(
                    gpu.first_pc,
                    Some(0x8001_0008),
                    "dma={dma}, blocks={blocks}"
                );
                assert!(!bus.conformance_wants_pc());
            }
        }
    }

    /// `Cpu::run` from decoded blocks, in chunks of every size, leaves the
    /// same machine as the plain interpreter stepping one at a time.
    #[test]
    fn batched_runs_match_single_steps() {
        let (mut plain, mut plain_bus) = machine(false);
        for _ in 0..60_000 {
            plain.step(&mut plain_bus).expect("step");
        }
        // The program went round its loop and took the overflow trap.
        assert!(
            plain.exception_counts()[12] >= 5,
            "{:?}",
            plain.exception_counts()
        );
        for chunk in [1u64, 3, 17, 1000, 60_000] {
            let (mut cpu, mut bus) = machine(true);
            let mut done = 0;
            while done < 60_000 {
                let (ran, result) =
                    cpu.run(&mut bus, chunk.min(60_000 - done), u64::MAX, |_| false);
                result.expect("run");
                done += ran;
            }
            assert!(cpu.blocks_built() > 0, "chunk {chunk}: no blocks were used");
            assert_eq!(digest(&cpu), digest(&plain), "CPU differs, chunk {chunk}");
            assert_eq!(
                digest(&bus),
                digest(&plain_bus),
                "bus differs, chunk {chunk}"
            );
        }
    }

    /// `until_cycle` stops on the same instruction as checking the clock
    /// after every step.
    #[test]
    fn run_stops_at_the_cycle_limit() {
        let (mut plain, mut plain_bus) = machine(false);
        let limit = 150_000;
        let mut steps = 0;
        while plain_bus.cycles() < limit {
            plain.step(&mut plain_bus).expect("step");
            steps += 1;
        }
        let (mut cpu, mut bus) = machine(true);
        let (ran, result) = cpu.run(&mut bus, u64::MAX, limit, |_| false);
        result.expect("run");
        assert_eq!(ran, steps);
        assert_eq!(digest(&cpu), digest(&plain));
        assert_eq!(digest(&bus), digest(&plain_bus));
    }

    #[test]
    fn disabled_cop2_memory_traps_match_single_steps() {
        for opcode in [0x32, 0x3a] {
            for branch in [None, Some(0x04), Some(0x05)] {
                let make = |blocks| {
                    let mut words = vec![i(0x0f, 0, 8, 0x8002)];
                    if let Some(branch) = branch {
                        words.push(i(branch, 0, 0, 2));
                    }
                    words.extend([
                        i(opcode, 8, 0, 0),
                        i(0x09, 9, 9, 1),
                        (0x02 << 26) | (0x0001_0000 >> 2),
                        0,
                    ]);
                    let bytes: Vec<_> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
                    let mut bus = Bus::new_without_bios();
                    bus.load_exe_payload(0x8001_0000, &bytes);
                    let mut cpu = Cpu::new();
                    cpu.set_block_cache_enabled(false);
                    cpu.seed_from_exe(0x8001_0000, 0, Some(0x801f_ff00));
                    // Warm the instruction cache while COP2 is usable, then
                    // disable it at the loop entry to exercise decoded ops.
                    loop {
                        cpu.step(&mut bus).unwrap();
                        if cpu.tick > 50 && cpu.pc == 0x8001_0000 {
                            break;
                        }
                        assert!(cpu.tick < 1000);
                    }
                    cpu.cop0[12] &= !(1 << 30);
                    cpu.set_block_cache_enabled(blocks);
                    (cpu, bus)
                };
                let (mut plain, mut plain_bus) = make(false);
                let (mut cached, mut cached_bus) = make(true);
                for _ in 0..20 {
                    plain.step(&mut plain_bus).unwrap();
                }
                let (ran, result) = cached.run(&mut cached_bus, 20, u64::MAX, |_| false);
                result.unwrap();
                assert_eq!(ran, 20);
                assert!(cached.blocks_built() > 0);
                assert_eq!(
                    cached.cop0[13], plain.cop0[13],
                    "cause opcode {opcode:x}, branch {branch:?}"
                );
                assert_eq!(
                    cached.pc, plain.pc,
                    "PC opcode {opcode:x}, branch {branch:?}"
                );
                assert_eq!(
                    digest(&cached),
                    digest(&plain),
                    "CPU opcode {opcode:x}, branch {branch:?}"
                );
                assert_eq!(
                    digest(&cached_bus),
                    digest(&plain_bus),
                    "bus opcode {opcode:x}, branch {branch:?}"
                );
            }
        }
    }

    /// The table agrees with the definition on every combination of the
    /// fields the definition reads.
    #[test]
    fn classify_table_matches_the_definition() {
        for op in 0..64u32 {
            for funct in 0..64u32 {
                for rs in 0..32u32 {
                    for rt in 0..32u32 {
                        for high in [0u32, 1] {
                            let word = (op << 26) | (rs << 21) | (rt << 16) | (high << 25) | funct;
                            // Bit 25 is rs bit 4; keep the field set as built.
                            assert_eq!(classify(word), classify_by_fields(word), "word {word:08x}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn classes_of_common_encodings() {
        assert_eq!(classify(0x0000_0000), Some(OpClass::Alu)); // nop
        assert_eq!(classify(0x27bd_ffe8), Some(OpClass::Alu)); // addiu sp, sp, -24
        assert_eq!(classify(0x2021_0001), Some(OpClass::Other)); // addi at, at, 1
        assert_eq!(classify(0x8fbf_0010), Some(OpClass::Load)); // lw ra, 16(sp)
        assert_eq!(classify(0xafbf_0010), Some(OpClass::Store)); // sw ra, 16(sp)
        assert_eq!(classify(0x03e0_0008), Some(OpClass::Branch)); // jr ra
        assert_eq!(classify(0x0c00_0000), Some(OpClass::Branch)); // jal
        assert_eq!(classify(0x4a18_0001), Some(OpClass::GteCommand)); // rtps
        assert_eq!(classify(0x4808_0000), Some(OpClass::Other)); // mfc2
        assert_eq!(classify(0x4000_6000), Some(OpClass::Other)); // mfc0
        assert_eq!(classify(0x4084_6000), Some(OpClass::Terminator)); // mtc0 a0, sr
        assert_eq!(classify(0x4200_0010), Some(OpClass::Terminator)); // rfe
        assert_eq!(classify(0x0000_000c), Some(OpClass::Terminator)); // syscall
        assert_eq!(classify(0xfc00_0000), None);
    }
}
