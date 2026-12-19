//! System bus: owns physical memory and dispatches loads to regions.
//!
//! Current coverage: RAM, BIOS, scratchpad. Everything else panics on
//! access -- deliberately, because we want unmapped reads to be loud
//! until each region's owning module (GPU, SPU, CD-ROM, …) is wired up.
//!
//! ## Provenance
//!
//! The memory map, region wait states, register decoding and device wiring
//! come from nocash PSX-SPX and from this project's own hardware-test
//! captures (several cycle costs name the records). Where a timing or an
//! event-service point is marked `gate-pinned`, it was first chosen to
//! reproduce a PCSX-Redux trace while the project still had a real-BIOS
//! path, and it stays because the compat frame hashes or the library boots
//! depend on it; no silicon measurement supports or contradicts it. This
//! module has not been rewritten clean-room as a whole; the DMA register
//! file, the scheduler, the SPU, the MDEC and the SIO model it drives have.
//! See `LICENSE` and `docs/PROVENANCE.md`.

use psx_hw::memory::{self, to_physical};
use thiserror::Error;

use crate::cdrom::CdRom;
use crate::dma::Dma;
use crate::gpu::Gpu;
use crate::irq::{Irq, IrqSource};
use crate::mmio_trace::{MmioKind, MmioTrace};
use crate::sio::Sio0;
use crate::sio1::Sio1;
use crate::spu::Spu;
use crate::telemetry::GuestTelemetry;
use crate::timers::Timers;

mod block_support;
mod cc_dma;
#[cfg(feature = "strict-exp2")]
mod exp2_strict;
mod idle;
mod jit_support;
mod mmio_fast;
pub(crate) use mmio_fast::IoWord;

use block_support::RamPages;
pub(crate) use block_support::RamStamp;
pub use cc_dma::{CcDmaEvent, CcDmaMode, CC_BUS_BITS};
mod memory_timing;
mod timing;

pub(crate) use memory_timing::AccessWidth;
use memory_timing::MemoryControl;
use timing::*;

/// Physical address of `I_STAT` (interrupt status / ack register).
const IRQ_STAT_ADDR: u32 = 0x1f80_1070;
/// Physical address of `I_MASK` (interrupt enable register).
const IRQ_MASK_ADDR: u32 = 0x1f80_1074;
/// DMA channel 2 (GPU) CHCR: the store that starts a GPU list, for the
/// conformance report's GP0(1Fh) site.
#[cfg(feature = "conformance")]
const DMA2_CHCR_ADDR: u32 = 0x1f80_10a8;

/// `#[serde(with = "big_bytes")]` for boxed fixed-size byte buffers
/// (`Bus::ram`, `Bus::io`). Plain `Box<[u8; N]>: Serialize` would work
/// too (serde's array impl covers arbitrary `N` via const generics),
/// but it walks the array element-by-element through `serialize_seq`;
/// routing through `serde_bytes` instead hits `serialize_bytes`, which
/// postcard encodes as a flat length-prefixed byte run instead of one
/// varint-tagged element at a time -- worth it once `N` reaches
/// megabytes (`Bus::ram` is 2 MiB). `N` is inferred at each call site
/// from the field's declared array length, so one generic module
/// covers every boxed byte-array field on `Bus`.
pub(crate) mod big_bytes {
    use serde::{Deserialize as _, Deserializer, Serializer};

    pub fn serialize<S, const N: usize>(bytes: &[u8; N], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serde_bytes::serialize(bytes.as_slice(), serializer)
    }

    pub fn deserialize<'de, D, const N: usize>(deserializer: D) -> Result<Box<[u8; N]>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let buf = serde_bytes::ByteBuf::deserialize(deserializer)?;
        buf.into_vec()
            .into_boxed_slice()
            .try_into()
            .map_err(|v: Box<[u8]>| {
                serde::de::Error::custom(format!(
                    "save-state buffer has {} bytes, expected {N}",
                    v.len()
                ))
            })
    }
}

/// `#[serde(default = ...)]` target for the skipped [`Bus::bios`]
/// field -- `Box<[u8; N]>` has no `Default` impl for `N` this large
/// (std's array `Default` only goes up to 32), so a zeroed literal
/// stands in until the frontend load path overwrites it with the real
/// BIOS bytes.
fn default_bios() -> Box<[u8; memory::bios::SIZE]> {
    Box::new([0; memory::bios::SIZE])
}

fn gpu_linked_list_fifo_guard_from_env() -> bool {
    std::env::var("PSOXIDE_CHECK_GPU_LL_FIFO").as_deref() == Ok("1")
}

/// `PSOXIDE_GPU_DMA_OVERFLOW=drop` restores the FIFO model's original
/// handling of a linked-list node larger than the GPU FIFO: words that
/// arrive while it is full are discarded. It reproduces the Celeste 0.2.3
/// corruption, but on silicon (hwtest v1.24 case 224) such a list still
/// delivered its final GP0(1Fh), which the dropping rule loses, and which
/// words silicon loses is not yet known. By default the channel waits for
/// room instead, losing nothing.
fn gpu_dma_overflow_drops_from_env() -> bool {
    std::env::var("PSOXIDE_GPU_DMA_OVERFLOW").as_deref() == Ok("drop")
}

fn default_dram_refresh_deadline() -> u64 {
    memory_timing::DRAM_REFRESH_PERIOD_CYCLES
}

/// Errors constructing a [`Bus`].
#[derive(Error, Debug)]
pub enum BusError {
    /// BIOS image was not exactly 512 KiB.
    #[error("BIOS image must be exactly {expected} bytes, got {actual}")]
    BiosSize {
        /// Expected size in bytes.
        expected: usize,
        /// Size that was actually provided.
        actual: usize,
    },
}

/// State for the cycle-stepped linked-list transport (the FIFO DMA model,
/// default since hwtest v1.24). Serialized so a save taken mid-walk resumes
/// the walk.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct ExperimentalGpuList {
    address: u32,
    next: u32,
    remaining: u32,
    word: u32,
    setup_cycles: u32,
    need_header: bool,
    transfer: u32,
    headers: u32,
}

/// A sync-mode-1 transfer in flight on the GPU (channel 2) or the SPU
/// (channel 4). The data moves when the channel is kicked; this lets MADR and
/// the block count in BCR follow the clock the way the controller's do, so a
/// read mid-transfer, or after software stops it, sees how far it got.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
struct DmaBlockRun {
    start: u64,
    end: u64,
    /// Blocks the kick asked for: BCR's count, with 0 meaning 65,536.
    blocks: u32,
    block_words: u32,
    madr: u32,
    backward: bool,
    /// BCR's block count field at the kick; the live one counts down from it.
    count: u16,
}

/// Words a runaway block transfer (BCR block count 0, which the controller
/// reads as 65,536 blocks) moves before the host stops it.
const DMA_RUNAWAY_WORD_CAP: u32 = 1 << 22;
/// Setup clocks of a linked-list node with no payload (see
/// [`Bus::advance_experimental_gpu_list`]); every fourth node adds one.
const EMPTY_NODE_SETUP_CYCLES: u32 = 8;

/// Clocks between the starts of two CPU accesses to main RAM while the GPU
/// linked-list DMA is walking nodes: the walk takes the RAM bus in between.
/// hwtest on a console: 64 loads, each with a nop behind it or with three,
/// took 770 and 774 clocks against 513 and 579 with the channel idle (records
/// 0xFE, 0x1E5), and 64 stores back to back or with three nops each took 797
/// (0x1E1, 0x1E3): about 12 clocks an access however the accesses are spaced.
/// The same loads next to cached code or from the scratchpad cost nothing
/// (0x36, 0x1E7), and a walk that is waiting on a full GPU FIFO leaves the
/// CPU alone (list-busy cases 230 and 231, 76.83 against 76.77 clocks an
/// iteration).
const GPU_LIST_RAM_ACCESS_SPACING: u64 = 12;

/// The most clocks an internal register read waits for a streaming code fill.
/// Fitted to hwtest v2.1 record 0x1BA (32 GPUSTAT reads through evicted code,
/// 284 clocks on a console against 239 with no wait): the first read in each
/// refilled line gives way for three clocks.
const CODE_FILL_MMIO_WAIT_CAP: u64 = 3;

/// Extra clocks a CPU read of main RAM waits while a GPU block DMA streams
/// from it. hwtest record 0x145: 64 RAM loads started right after a block
/// transfer's kick took 1738 clocks against 510 with the channel idle, 19.2
/// a load, because the transfer reads the bus in 16-word bursts.
const GPU_BLOCK_RAM_READ_WAIT: u32 = 19;

/// Cycles the MDEC output DMA (DMA1) takes per 32-bit word it moves.
///
/// Source: this project's console profile of the v1.26 FMV player
/// (`docs/emulator-accuracy-from-silicon.md`, "Decode throughput"). On the
/// console one frame's MDEC decode plus column upload costs about 952k
/// cycles. With 24 cycles per word the same player profiles at 1016k / 960k /
/// 291k cycles (bitstream / decode / wait) over the whole movie with 43% of
/// frames late, matching the console's 43%. The earlier value of 8 was a
/// constant inherited from another emulator and gave about a third of the
/// console's decode time. The number is a throughput fit to one workload,
/// not a measured per-word latency.
const MDEC_OUT_CYCLES_PER_WORD: u64 = 24;

/// Start of the on-die I/O registers. Any CPU access at or above it may
/// change GPU or DMA state.
const IO_SPACE_START: u32 = 0x1f80_1000;

/// Verification mode for the bus-clock caches and batches: recompute the
/// plain way next to every cached or batched answer and assert they agree.
/// On in debug builds and with the `verify-busclock` feature; compiled out of
/// release builds.
const VERIFY_BUS_CLOCK: bool = cfg!(any(debug_assertions, feature = "verify-busclock"));

/// Line matcher behind [`Bus::watch_debug_console`].
#[derive(Debug)]
struct ConsoleWatch {
    prefixes: Vec<Vec<u8>>,
    line: Vec<u8>,
    hit: Option<Vec<u8>>,
}

impl ConsoleWatch {
    fn new(prefixes: Vec<Vec<u8>>) -> Self {
        Self {
            prefixes,
            line: Vec::new(),
            hit: None,
        }
    }

    fn push(&mut self, byte: u8) {
        if self.hit.is_some() {
            return;
        }
        if byte == b'\n' {
            let line = std::mem::take(&mut self.line);
            if self.prefixes.iter().any(|p| line.starts_with(p)) {
                self.hit = Some(line);
            }
        } else if byte != b'\r' && self.line.len() < 512 {
            self.line.push(byte);
        }
    }
}

/// The PS1 system bus.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Bus {
    #[serde(with = "big_bytes")]
    ram: Box<[u8; crate::ram::SIZE]>,
    /// Excluded from save states: the BIOS image is load-time
    /// configuration (whatever `.bin` the frontend pointed at), not
    /// mutable game state, and embedding a 512 KiB copy in every save
    /// file would be pure waste. `Default` gives an all-zero
    /// placeholder on deserialize; the frontend load path immediately
    /// overwrites it with the currently-running `Bus`'s real BIOS
    /// bytes before the restored `Bus` is used for anything.
    #[serde(skip, default = "default_bios")]
    bios: Box<[u8; memory::bios::SIZE]>,
    #[serde(with = "big_bytes")]
    scratchpad: Box<[u8; memory::scratchpad::SIZE]>,
    /// Write-echoes-on-read buffer for the MMIO window. **Placeholder.**
    /// Individual peripherals with real semantics (IRQ below, later GPU /
    /// SPU / CD-ROM / DMA / timers) intercept their own ranges ahead of
    /// this fallback; the rest of MMIO still round-trips writes to reads.
    #[serde(with = "big_bytes")]
    io: Box<[u8; memory::io::SIZE]>,
    /// Last value driven on the CPU data bus. On-die registers narrower than
    /// a word leave undriven lanes intact; instruction-cache refills and CPU
    /// stores also update this latch, making those open-bus bits observable.
    data_bus_latch: u32,
    /// Programmable external-bus wait states and the nine memory-control
    /// registers at `0x1F80_1000..=0x1F80_1020`.
    memory_control: MemoryControl,
    /// Interrupt controller (`I_STAT` / `I_MASK`). Accessed via the MMIO
    /// dispatch below and queried by the CPU each step to update
    /// `COP0.CAUSE.IP[2]`.
    irq: Irq,
    /// Root counters (Timer 0 / 1 / 2). Phase 2e is register-backing
    /// only; ticking lands with the cycle model.
    pub timers: Timers,
    /// DMA controller (7 channels + DPCR + DICR). Phase 2g is
    /// register-backing only; transfers land as subsystems come online.
    dma: Dma,
    /// GPU -- owns VRAM and handles the GP0/GP1 MMIO ports. The
    /// frontend's VRAM viewer reads `bus.gpu.vram` directly.
    pub gpu: Gpu,
    /// SPU -- full 24-voice ADPCM synthesis, ADSR envelopes, stereo
    /// mixing at 44.1 kHz. Output drains into `spu.audio_out`; the
    /// frontend pulls samples every frame via [`Spu::drain_audio`].
    /// Public so the frontend can access the audio queue + tests can
    /// inspect voice state directly.
    pub spu: Spu,
    /// SIO0 -- controller / memory-card port. Currently models a cold
    /// port with nothing connected; enough to satisfy BIOS init polls.
    sio0: Sio0,
    /// General-purpose serial port at `0x1F80_1050`.
    sio1: Sio1,
    /// CD-ROM controller -- byte-granular MMIO at 0x1F80_1800..=0x1803.
    /// Exposed public so diagnostics can inspect FIFO / command state.
    pub cdrom: CdRom,
    /// Motion decoder. Defensive stub today -- register shape is
    /// faithful (idle / empty status, DMA-enable latching, reset)
    /// but no real Huffman / IDCT / YUV→RGB. Games that poll MDEC
    /// status see plausible values instead of the unmapped 0xFFFF_FFFF.
    pub mdec: crate::mdec::Mdec,
    /// Cumulative CPU cycles retired since reset. Fed by `Cpu::step`
    /// via [`Bus::tick`]. Peripherals read this to schedule events
    /// (VBlank, timer ticks, DMA completion). Phase 4a just counts;
    /// Phase 4b starts firing IRQs off it.
    cycles: u64,
    /// Absolute CPU-cycle edge of the next 44.1 kHz SPU sample. Keeping this
    /// phase on the emulated bus avoids losing the fractional remainder when
    /// BIOS warmup hands execution to a frontend or fast-booted executable.
    #[serde(default = "default_spu_sample_deadline")]
    spu_sample_deadline: u64,
    /// Enable the short SPU-DMA acceptance aperture measured on the late PAL
    /// SCPH-9902. Earlier consoles accept a full DMA burst immediately after
    /// SPUCNT changes, which commercial games rely on during scene changes.
    #[serde(default)]
    scph_9902_spu_dma_aperture: bool,
    /// Completion point of the single-entry CPU main-RAM write buffer.
    #[serde(default)]
    ram_write_buffer_ready_cycle: u64,
    /// Absolute divider deadline for the next DRAM refresh request.
    #[serde(default = "default_dram_refresh_deadline")]
    dram_refresh_deadline: u64,
    /// Issue cycle of the previous CPU main-RAM access. Refresh arbitration
    /// distinguishes the eight- and nine-clock load streams measured on
    /// silicon.
    #[serde(default)]
    last_cpu_ram_access_cycle: u64,
    /// Cycle until which the last I-cache line fill holds the RAM bus. The
    /// core streams instructions out of a fill while it is still running, so
    /// anything else that needs RAM in the meantime (a data load, an uncached
    /// fetch, another fill) waits for this.
    #[serde(default)]
    code_fill_busy_until: u64,
    /// A line fill is streaming: the core is executing its words as they
    /// arrive. Ends when execution runs off the filled words or jumps away.
    #[serde(default)]
    code_stream_active: bool,
    /// Bus cycle of the last branch-boundary drain (`drain_scheduler_events_post_op`),
    /// where timers would have been advanced before they went lazy. Saved:
    /// `settle_lazy_timers` advances the timers to it before a video timing change, so
    /// a restore that lost it would drop the time since the timers last ran.
    last_post_op_cycle: u64,
    /// Per 4 KiB page of main RAM, a count of writes (CPU stores, DMA,
    /// host loads), and an id for this RAM's lifetime. A decoded block
    /// (`cpu/block.rs`) that checked RAM against its words keeps that
    /// result while its pages' counts are unchanged. Host-side.
    #[serde(skip, default = "RamPages::new")]
    ram_pages: RamPages,
    /// Where the guest fed the GPU from, for the conformance report's
    /// GP0(1Fh) site (`crate::conformance`). Diagnostic only.
    #[serde(skip)]
    conformance_gpu_site: crate::conformance::GpuSite,
    /// Physical address of the next word the stream will deliver, and one
    /// past the last.
    #[serde(default)]
    code_stream_next: u32,
    #[serde(default)]
    code_stream_end: u32,
    /// Cycle at which `code_stream_next` arrives.
    #[serde(default)]
    code_stream_next_ready: u64,
    /// The instruction being executed was fetched from main RAM uncached, so
    /// a RAM data access it makes shares the bus with that fetch.
    #[serde(default)]
    code_fetch_on_ram_bus: bool,
    /// The instruction being executed came straight out of the I-cache.
    #[serde(default)]
    last_fetch_hit: bool,
    /// Set by a RAM load issued from cached code; taken by the CPU to open
    /// the load shadow.
    #[serde(default)]
    ram_load_from_cached_code: bool,
    /// Completion cycles of the stores queued in the BIU write buffer, oldest
    /// first. Zero means an empty slot.
    #[serde(default)]
    write_queue: [u64; 4],
    // VBlank scheduling lives in `scheduler` under
    // [`EventSlot::VBlank`]. Seeded at `FIRST_VBLANK_CYCLE` by
    // `Bus::new`; every VBlank handler invocation re-schedules the
    // next one `VBLANK_PERIOD_CYCLES` later.
    /// Unified event scheduler: the queue of per-slot deadlines that owns
    /// DMA / CDROM / VBlank / SPU / MDEC / SIO timings. See
    /// [`crate::scheduler`] for the model.
    ///
    /// Migration status: DMA channel completions (slots `GpuDma`,
    /// `OtcDma`, `CdDma`, `MdecInDma`, `MdecOutDma`, `SpuDma`)
    /// run through the scheduler. VBlank, CDROM command / read
    /// events, SPU async, SIO -- still on their legacy per-subsystem
    /// timers; migrations land in follow-up commits.
    pub scheduler: crate::scheduler::Scheduler,
    /// Bounded ring buffer of recent MMIO accesses. Zero-sized and
    /// no-op at every call site unless the `trace-mmio` Cargo feature
    /// is enabled -- see `mmio_trace.rs` for the rationale. Debug
    /// tooling -- excluded from save states.
    #[serde(skip)]
    pub mmio_trace: MmioTrace,
    /// Limit-study oracles (see `limits.rs`). Off unless the
    /// `PSOXIDE_LIMIT_*` environment names some; excluded from save
    /// states (a restored bus re-reads the environment).
    #[serde(skip, default = "crate::limits::LimitOracles::from_env")]
    pub limits: crate::limits::LimitOracles,
    /// Out-of-band profiler/debug telemetry emitted by instrumented
    /// homebrew through the Expansion 2 debug port. Debug tooling --
    /// excluded from save states.
    #[serde(skip)]
    pub telemetry: GuestTelemetry,
    /// Dev kit PC link: host file access through `BREAK 0x101..0x107`
    /// (see `pcdrv.rs`). `None` unless a launcher opts in; host file
    /// handles are not part of a save state.
    #[serde(skip)]
    pcdrv: Option<Box<crate::pcdrv::PcDrv>>,
    /// When true, the CPU replaces fetches at `0xA0` / `0xB0` / `0xC0`
    /// with a host-Rust implementation of the BIOS syscall they
    /// dispatch to. Off by default; turned on by [`Bus::enable_hle_bios`] -- typically right after
    /// side-loading an EXE that wants BIOS services but skipped the
    /// BIOS's own init.
    pub hle_bios_enabled: bool,
    /// Per-(table, func) count of HLE BIOS calls. Diagnostic only.
    /// `[table][func]` where table is 0=A, 1=B, 2=C. Excluded from
    /// save states.
    #[serde(skip, default = "default_hle_bios_calls")]
    hle_bios_calls: [[u32; 256]; 3],
    /// First-occurrence records of HLE BIOS calls that were stubbed or not
    /// implemented, in first-call order. Diagnostic only; excluded from
    /// save states.
    #[serde(skip)]
    hle_bios_records: Vec<crate::hle_bios::CallRecord>,
    /// Kernel patch routines seen at B(56h)/B(57h). Diagnostic only;
    /// the applied effects live in guest RAM.
    #[serde(skip)]
    hle_bios_patches: Vec<(String, u32)>,
    /// Shift-JIS codes games asked B(51h) Krom2RawAdd for. Diagnostic
    /// (which glyphs the HLE font must draw); excluded from save states.
    #[serde(skip)]
    hle_font_requests: std::collections::BTreeSet<u16>,
    /// Stop the CPU with [`crate::cpu::ExecutionError::HleUnimplemented`]
    /// on the first unimplemented HLE BIOS call instead of returning 0.
    /// Defaults to the `PSOXIDE_HLE_STRICT` environment switch; excluded
    /// from save states (a restored bus re-reads the environment).
    #[serde(skip, default = "hle_strict_from_env")]
    hle_strict: bool,
    /// HSync cycles for the current video region (NTSC = 2172,
    /// PAL = 2167). Used by the timer bank's HBlank source and by
    /// the VBlank scheduler. Flipped by [`Bus::set_pal_mode`];
    /// defaults to NTSC for existing parity tests.
    hsync_cycles: u64,
    /// HSync cadence used by the VBlank scheduler. A GP1 display-mode write
    /// switches the PAL/NTSC thresholds at once, but the VBlank already
    /// scheduled keeps the previous line cadence; keeping this separate from
    /// Timer 1's HBlank source preserves that phase. Pinned by the PAL
    /// titles' compat frame hashes; the console's behaviour is unmeasured.
    vblank_hsync_cycles: u64,
    /// VBlank period in cycles -- one full non-interlaced field at the
    /// current video region. 571_236 for NTSC, 680_438 for PAL at the
    /// canonical physical scanline periods.
    vblank_period: u64,
    /// Addresses we've already logged as unmapped reads. Keeps
    /// log noise bounded when a buggy game pokes a bad pointer
    /// in a tight loop. Excluded from save states.
    #[serde(skip)]
    unmapped_read_seen: std::collections::BTreeSet<u32>,
    /// Same, writes. Separate so read + write to the same bad
    /// address both log at least once. Excluded from save states.
    #[serde(skip)]
    unmapped_write_seen: std::collections::BTreeSet<u32>,
    /// Diagnostic: when true, every DMA-completion schedule pushes
    /// a record to `dma_log`. Off by default -- only the
    /// `probe_dma_schedules` example flips it on. Excluded from save
    /// states.
    #[serde(skip)]
    dma_log_enabled: bool,
    /// Per-channel cycle a transfer started, while it is in flight.
    /// Diagnostic only (debug UI), excluded from save states.
    #[serde(skip)]
    dma_active_since: [Option<u64>; 7],
    /// Per-channel cycles spent between transfer start and completion.
    #[serde(skip)]
    dma_busy_cycles: [u64; 7],
    #[serde(skip)]
    dma_log: Vec<(String, u64, u64, u64)>,
    /// Optional linked-list GPU DMA node trace used to diagnose ordering-table
    /// corruption/order changes without perturbing guest code generation.
    #[serde(skip)]
    gpu_linked_list_log_enabled: bool,
    /// Opt-in packing diagnostic; not a finite-FIFO overflow model.
    #[serde(skip, default = "gpu_linked_list_fifo_guard_from_env")]
    gpu_linked_list_fifo_guard: bool,
    #[serde(skip, default = "gpu_dma_overflow_drops_from_env")]
    gpu_dma_overflow_drops: bool,
    /// Cache-control / DMA tripwire (`PSOXIDE_CHECK_CC_DMA`); see `bus/cc_dma.rs`.
    #[serde(skip, default = "cc_dma::cc_dma_mode_from_env")]
    cc_dma_mode: CcDmaMode,
    #[serde(skip)]
    cc_dma_hits: u64,
    /// Stores beyond the Expansion 2 window are a data bus error
    /// (`PSOXIDE_STRICT_EXP2`); see `bus/exp2_strict.rs`.
    #[cfg(feature = "strict-exp2")]
    #[serde(skip, default = "exp2_strict::exp2_strict_from_env")]
    exp2_strict: bool,
    /// Channel 2 is armed and waiting for the GPU's DMA request. Saved as it is: a
    /// transfer already running (a linked-list walk, a block awaiting its completion
    /// event) has it clear, and a restore that assumed it set would start that
    /// transfer again from its first word.
    gpu_dma_waiting_for_request: bool,
    /// Cycles the block transfer just started waited on the GPU's FIFO; read
    /// once by `run_dma_channel` to place the streaming window.
    #[serde(skip)]
    gpu_dma_wait: u32,
    experimental_gpu_list: Option<ExperimentalGpuList>,
    /// Earliest cycle the next CPU access to main RAM may start while a list
    /// walk moves (see [`GPU_LIST_RAM_ACCESS_SPACING`]). Emulated bus timing: a
    /// walk in flight at the save would otherwise let the first access after the
    /// restore start up to a spacing early.
    gpu_list_ram_next: u64,
    /// In-flight sync-mode-1 transfers: channel 2, channel 4.
    dma_block_runs: [Option<DmaBlockRun>; 2],
    /// While a linked-list walk is active: the bus cycle up to which every
    /// clock advance is a quiet batch of `advance_cycles_slow` (the walk
    /// only counts down its setup delay or waits, the GPU FIFO only decays
    /// credit). 0 when unknown. Any access to I/O space, scheduler drain,
    /// DMA start or limit change clears it; the slow path recomputes it.
    /// Derived, not saved.
    #[serde(skip)]
    gpu_quiet_until: u64,
    /// Stop request armed by [`Bus::watch_debug_console`]. Not saved.
    #[serde(skip)]
    console_watch: Option<ConsoleWatch>,
    /// The cycle at which the last [`Bus::refresh_gpu_quiet_until`] found the
    /// walk not quiet at all (a zero-length span). Together with
    /// `gpu_quiet_until == cycles` it says that state is known to be unchanged
    /// since then, which lets a zero-cycle advance skip the recomputation.
    /// Derived, not saved.
    #[serde(skip)]
    gpu_quiet_zero_at: u64,
    /// Cache of [`Bus::gpu_list_walk_is_moving`]: its value for every cycle
    /// below `gpu_moving_until`, valid only while `gpu_quiet_until` is not 0
    /// (every state change that clears that clears this) and cleared by each
    /// refresh. Derived, not saved.
    #[serde(skip)]
    gpu_moving_until: u64,
    #[serde(skip)]
    gpu_moving: bool,
    /// Id of the next linked-list transfer; stamped into the walk in flight (and the
    /// optional node log), so saved with it to keep a restored state byte-identical.
    gpu_linked_list_transfer: u32,
    #[serde(skip)]
    gpu_linked_list_log: Vec<(u32, u32, u32)>,
}

/// `#[serde(default = ...)]` target for the skipped
/// [`Bus::hle_bios_calls`] field -- the outer `[T; 3]` would satisfy
/// `Default` on its own, but `T = [u32; 256]` doesn't, so the whole
/// nested array needs an explicit zeroed literal.
fn hle_strict_from_env() -> bool {
    std::env::var("PSOXIDE_HLE_STRICT").is_ok_and(|value| value != "0" && !value.is_empty())
}

fn default_hle_bios_calls() -> [[u32; 256]; 3] {
    [[0; 256]; 3]
}

fn default_spu_sample_deadline() -> u64 {
    crate::spu::SAMPLE_CYCLES
}

impl Bus {
    /// Build a bus around a 512 KiB ROM image. Crate-internal: PSoXide
    /// loads no BIOS; the ROM is the HLE kernel's image
    /// ([`Self::new_without_bios`]) or, in tests, code placed at the reset
    /// vector. RAM and scratchpad are zero-initialised; hardware leaves them
    /// in an undefined state, but zeroing is deterministic.
    pub(crate) fn new(bios: Vec<u8>) -> Result<Self, BusError> {
        if bios.len() != memory::bios::SIZE {
            return Err(BusError::BiosSize {
                expected: memory::bios::SIZE,
                actual: bios.len(),
            });
        }

        let bios_arr: Box<[u8; memory::bios::SIZE]> = bios
            .into_boxed_slice()
            .try_into()
            .expect("size was just checked");

        let mut bus = Self {
            ram: zeroed_box(),
            bios: bios_arr,
            scratchpad: zeroed_box(),
            io: zeroed_box(),
            data_bus_latch: u32::MAX,
            memory_control: MemoryControl::default(),
            irq: Irq::new(),
            timers: Timers::new(),
            dma: Dma::new(),
            gpu: {
                let mut gpu = Gpu::new();
                gpu.set_dma_fifo_model(crate::gpu::dma_fifo_model_from_env());
                gpu
            },
            spu: Spu::new(),
            sio0: Sio0::new(),
            sio1: Sio1::new(),
            cdrom: CdRom::new(),
            mdec: crate::mdec::Mdec::new(),
            cycles: 0,
            spu_sample_deadline: default_spu_sample_deadline(),
            scph_9902_spu_dma_aperture: false,
            ram_write_buffer_ready_cycle: 0,
            dram_refresh_deadline: default_dram_refresh_deadline(),
            last_cpu_ram_access_cycle: 0,
            code_fill_busy_until: 0,
            code_stream_active: false,
            last_post_op_cycle: 0,
            ram_pages: RamPages::new(),
            code_stream_next: 0,
            code_stream_end: 0,
            code_stream_next_ready: 0,
            code_fetch_on_ram_bus: false,
            last_fetch_hit: false,
            ram_load_from_cached_code: false,
            write_queue: [0; 4],
            scheduler: {
                let mut s = crate::scheduler::Scheduler::new();
                // Seed the first VBlank at scanline 243. Every fire
                // of `EventSlot::VBlank` in `drain_scheduler_events`
                // reschedules the next one.
                s.schedule(crate::scheduler::EventSlot::VBlank, 0, FIRST_VBLANK_CYCLE);
                // SPU uses its serialized absolute sample deadline directly in
                // the inclusive bus event drain. No scheduler slot is needed,
                // including when restoring older states with no SpuMix slot.
                s
            },
            mmio_trace: MmioTrace::new(),
            conformance_gpu_site: Default::default(),
            limits: crate::limits::LimitOracles::from_env(),
            telemetry: GuestTelemetry::new(),
            pcdrv: None,
            hle_bios_enabled: false,
            hle_bios_calls: [[0; 256]; 3],
            hle_bios_records: Vec::new(),
            hle_font_requests: std::collections::BTreeSet::new(),
            hle_bios_patches: Vec::new(),
            hle_strict: hle_strict_from_env(),
            hsync_cycles: HSYNC_CYCLES_NTSC,
            vblank_hsync_cycles: HSYNC_CYCLES_NTSC,
            vblank_period: VBLANK_PERIOD_CYCLES_NTSC,
            unmapped_read_seen: std::collections::BTreeSet::new(),
            unmapped_write_seen: std::collections::BTreeSet::new(),
            dma_log_enabled: false,
            dma_active_since: [None; 7],
            dma_busy_cycles: [0; 7],
            dma_log: Vec::new(),
            gpu_linked_list_log_enabled: false,
            gpu_linked_list_fifo_guard: gpu_linked_list_fifo_guard_from_env(),
            gpu_dma_overflow_drops: gpu_dma_overflow_drops_from_env(),
            cc_dma_mode: cc_dma::cc_dma_mode_from_env(),
            cc_dma_hits: 0,
            #[cfg(feature = "strict-exp2")]
            exp2_strict: exp2_strict::exp2_strict_from_env(),
            gpu_dma_waiting_for_request: false,
            gpu_dma_wait: 0,
            experimental_gpu_list: None,
            gpu_list_ram_next: 0,
            dma_block_runs: [None; 2],
            gpu_quiet_until: 0,
            console_watch: None,
            gpu_quiet_zero_at: 0,
            gpu_moving_until: 0,
            gpu_moving: false,
            gpu_linked_list_transfer: 0,
            gpu_linked_list_log: Vec::new(),
        };

        bus.maybe_poison_memory();
        Ok(bus)
    }

    /// Debug aid for hardware-only bugs. Real hardware powers up with garbage
    /// in RAM and VRAM; the emulator zeroes them, which hides guest code that
    /// reads memory before writing it (an uninitialized read returns 0 here but
    /// noise on silicon). Setting `PSOXIDE_POISON_MEM` fills RAM, scratchpad,
    /// and VRAM with a non-zero pattern (a hex byte like `0xAA`, or `1` for the
    /// 0xAA default) so those reads surface as visible corruption. No-op when
    /// the env var is unset, so normal/parity runs stay deterministic.
    fn maybe_poison_memory(&mut self) {
        let Ok(spec) = std::env::var("PSOXIDE_POISON_MEM") else {
            return;
        };
        let byte = Self::poison_byte(&spec);
        self.ram.fill(byte);
        self.ram_pages.touch_all();
        self.scratchpad.fill(byte);
        let halfword = (u16::from(byte) << 8) | u16::from(byte);
        self.gpu.vram.words_mut().fill(halfword);
        eprintln!("[poison] RAM + scratchpad + VRAM filled with 0x{byte:02x}");
    }

    /// Build a deterministic bus for HLE-BIOS side-loaded homebrew.
    ///
    /// The synthetic BIOS contains the retail reset-vector word and is zero
    /// elsewhere because execution starts from a PSX-EXE entry point. Keeping
    /// the architecturally visible first word makes ROM probes agree with
    /// hardware without pretending to provide copyrighted firmware. Callers
    /// must enable HLE BIOS dispatch before running guests that use the
    /// `0xA0` / `0xB0` / `0xC0` syscall tables. Do not use this for
    /// retail disc boot or parity checks against a real BIOS.
    pub fn new_without_bios() -> Self {
        let mut bios = vec![0u8; memory::bios::SIZE];
        bios[..4].copy_from_slice(&0x3c08_0013u32.to_le_bytes());
        // The HLE kernel's character font, where B(51h) points games.
        crate::hle_font::install(&mut bios);
        Self::new(bios).expect("synthetic BIOS size is fixed")
    }

    /// Switch to PAL video timing: 50 Hz refresh, 314-scanline
    /// frames, 2167 HSync cycles. Resets the VBlank scheduler to
    /// the PAL first-VBlank cycle + period, and reconfigures the
    /// HBlank tick rate for Timer 1. PAL retail games select this
    /// through GP1 display-mode writes; NTSC is the reset default.
    ///
    /// Calling this after any stepping has already happened leaves
    /// cumulative `cycles` in place -- the next VBlank will still
    /// fire at the correct *frame* boundary even if mid-frame.
    pub fn set_pal_mode(&mut self) {
        self.set_video_region(true);
    }

    /// Switch to NTSC video timing: approximately 59.8 Hz refresh,
    /// 263-scanline frames, 2172 HSync cycles.
    pub fn set_ntsc_mode(&mut self) {
        self.set_video_region(false);
    }

    fn set_video_region(&mut self, pal: bool) {
        let old = current_video_params(self.vblank_hsync_cycles, self.vblank_period);
        let (hsync, first_vblank, canonical_period, start_scanline, total_scanlines) = if pal {
            (
                HSYNC_CYCLES_PAL,
                FIRST_VBLANK_CYCLE_PAL,
                VBLANK_PERIOD_CYCLES_PAL,
                VBLANK_START_SCANLINE_PAL,
                HSYNC_TOTAL_PAL,
            )
        } else {
            (
                HSYNC_CYCLES_NTSC,
                FIRST_VBLANK_CYCLE_NTSC,
                VBLANK_PERIOD_CYCLES_NTSC,
                VBLANK_START_SCANLINE_NTSC,
                HSYNC_TOTAL_NTSC,
            )
        };
        if self.hsync_cycles == hsync {
            return;
        }
        let vblank_hsync = if self.cycles == 0 {
            hsync
        } else {
            old.map(|old| old.hsync).unwrap_or(hsync)
        };
        let period = if self.cycles == 0 {
            canonical_period
        } else {
            vblank_hsync.saturating_mul(total_scanlines)
        };
        let delay = if self.cycles == 0 {
            first_vblank
        } else {
            let current_scanline = old
                .and_then(|old| {
                    self.scheduler
                        .target(crate::scheduler::EventSlot::VBlank)
                        .map(|t| (old, t))
                })
                .map(|(old, next_vblank)| {
                    estimate_current_scanline(
                        self.cycles,
                        next_vblank,
                        old.period,
                        old.hsync,
                        old.start_scanline,
                        old.total_scanlines,
                    )
                })
                .unwrap_or(0)
                % total_scanlines;
            let line_phase = old
                .and_then(|old| {
                    self.scheduler
                        .target(crate::scheduler::EventSlot::VBlank)
                        .map(|t| (old, t))
                })
                .map(|(old, next_vblank)| {
                    estimate_scanline_phase(self.cycles, next_vblank, old.period, old.hsync)
                })
                .unwrap_or(0);
            let remaining_lines = if current_scanline < start_scanline {
                start_scanline - current_scanline
            } else {
                total_scanlines - current_scanline + start_scanline
            };
            // The scheduled VBlank is not recalculated by the display-mode
            // write, so the next one remains aligned to the old hsync
            // cadence while using the new region's VBlank-start scanline
            // (gate-pinned, see `vblank_hsync_cycles`).
            remaining_lines
                .saturating_mul(vblank_hsync)
                .saturating_sub(line_phase)
                .saturating_add(4)
                .max(1)
        };
        self.hsync_cycles = hsync;
        self.vblank_hsync_cycles = vblank_hsync;
        self.vblank_period = period;
        self.scheduler.cancel(crate::scheduler::EventSlot::VBlank);
        // Preserve the current scanline phase across the region switch:
        // the beam keeps running when GP1 changes the video mode, and
        // restarting from scanline 0 makes PAL games miss the next VBlank
        // by a large fraction of a frame.
        self.scheduler
            .schedule(crate::scheduler::EventSlot::VBlank, self.cycles, delay);
    }

    /// Current HSync period in CPU cycles -- NTSC = 2172, PAL = 2167.
    pub fn hsync_cycles(&self) -> u64 {
        self.hsync_cycles
    }

    /// Select the late PAL PSone memory-controller profile measured on an
    /// SCPH-9902. This is applied after a substitute earlier PAL BIOS warmup,
    /// whose own register programming reflects different motherboard timing.
    pub fn apply_scph_9902_profile(&mut self) {
        self.memory_control = MemoryControl::default();
        self.scph_9902_spu_dma_aperture = true;
        self.spu.apply_scph_9902_profile();
        self.timers.set_vblank_sync_offset_lines(29);
        self.timers.set_counter_read_extra_hold(0, 8);
        self.timers.set_timer0_dot_read_extra_hold(5);
        self.timers.set_counter_read_extra_hold(2, 5);
    }

    /// Restore the observable retail BIOS shell SPU handoff used by warm disc
    /// fast boot after the abbreviated kernel warmup skips the shell itself.
    pub fn apply_retail_bios_shell_audio_profile(&mut self) {
        self.spu.apply_retail_bios_shell_audio_profile();
    }

    /// Apply the SPU state a disc executable finds after a real boot, for
    /// the HLE path that has no BIOS shell to program it.
    pub fn apply_hle_entry_audio_profile(&mut self) {
        self.spu.apply_hle_entry_audio_profile();
    }

    /// Byte named by a `PSOXIDE_POISON_MEM` value (`1`/`true`/`yes`/empty is `0xAA`).
    pub(crate) fn poison_byte(spec: &str) -> u8 {
        match spec.trim() {
            "" | "1" | "true" | "yes" => 0xaa,
            s => u8::from_str_radix(s.trim_start_matches("0x"), 16).unwrap_or(0xaa),
        }
    }

    /// Overwrite `len` bytes of RAM from `start_addr` (any segment) with
    /// bytes from `next`. Entry states use this for memory a BIOS leaves
    /// undefined.
    pub(crate) fn fill_ram_with(
        &mut self,
        start_addr: u32,
        len: usize,
        mut next: impl FnMut() -> u8,
    ) {
        let start = (start_addr & crate::ram::MASK) as usize;
        let end = (start + len).min(crate::ram::SIZE);
        if end <= start {
            return;
        }
        for byte in &mut self.ram[start..end] {
            *byte = next();
        }
        self.ram_pages.touch_range(start, end - start);
    }

    /// Overwrite the scratchpad with bytes from `next`.
    pub(crate) fn fill_scratchpad_with(&mut self, mut next: impl FnMut() -> u8) {
        for byte in self.scratchpad.iter_mut() {
            *byte = next();
        }
    }

    /// Overwrite VRAM with halfwords from `next`.
    pub(crate) fn fill_vram_with(&mut self, mut next: impl FnMut() -> u16) {
        for word in self.gpu.vram.words_mut().iter_mut() {
            *word = next();
        }
    }

    /// Load DICR verbatim, including the write-1-to-clear flag bits a
    /// guest store cannot set. Used to reproduce the DMA interrupt state
    /// the BIOS leaves at EXE entry; it raises no interrupt.
    pub(crate) fn set_dicr_raw(&mut self, value: u32) {
        self.dma.dicr = value;
    }

    /// Current VBlank period -- one frame in cycles.
    pub fn vblank_period(&self) -> u64 {
        self.vblank_period
    }

    /// Turn on HLE BIOS interception. Call after side-loading an EXE
    /// that expects BIOS services to be live without running the real
    /// BIOS boot sequence. Never enable when validating parity -- the
    /// oracle emulator runs the real BIOS ROM and will diverge.
    pub fn enable_hle_bios(&mut self) {
        self.enable_hle_bios_with(crate::hle_kernel::KernelConfig::default());
    }

    /// [`Bus::enable_hle_bios`] with the kernel sized from a disc's
    /// SYSTEM.CNF. Lays out the HLE kernel in low RAM: dispatch tables and
    /// trap stubs, kernel heap with the ExCB/EvCB/PCB/TCB control blocks,
    /// and the table of tables at 0x100 (so homebrew exception hooks find
    /// the documented process/thread pointers). The guest remains free to
    /// replace table entries, such as the unresolved-exception slot A(40h).
    pub fn enable_hle_bios_with(&mut self, config: crate::hle_kernel::KernelConfig) {
        self.hle_bios_enabled = true;
        crate::hle_kernel::install(self, config);
    }

    /// Plug a digital controller into port 1 so homebrew / commercial
    /// games can poll for button state. Convenience: most single-player
    /// games use port 1 only.
    pub fn attach_digital_pad_port1(&mut self) {
        let old = std::mem::take(self.sio0.port1_mut());
        let memcard = old.into_memcard();
        let mut device = crate::pad::PortDevice::empty().with_pad(crate::pad::DigitalPad::new());
        if let Some(card) = memcard {
            device = device.with_memcard(card);
        }
        self.sio0.attach_port1(device);
    }

    /// Plug an original digital-only controller into port 1. Unlike the
    /// default DualShock-compatible pad, this device ignores analog-mode
    /// negotiation and always reports ID 0x41.
    pub fn attach_original_digital_pad_port1(&mut self) {
        let old = std::mem::take(self.sio0.port1_mut());
        let memcard = old.into_memcard();
        let mut device =
            crate::pad::PortDevice::empty().with_pad(crate::pad::DigitalPad::new_digital_only());
        if let Some(card) = memcard {
            device = device.with_memcard(card);
        }
        self.sio0.attach_port1(device);
    }

    /// Unplug the controller from port 1 while preserving its memory card.
    pub fn detach_pad_port1(&mut self) {
        let device = std::mem::take(self.sio0.port1_mut()).without_pad();
        self.sio0.attach_port1(device);
    }

    /// Immutable access to SIO0 for diagnostics.
    pub fn sio0(&self) -> &Sio0 {
        &self.sio0
    }

    /// Plug a memory card into port 1 with the given backing
    /// contents (128 KiB buffer, typically loaded from a
    /// `.mcd` file). Pass an empty `Vec` to start with a fresh
    /// card. Keeps any pad already attached -- real hardware
    /// multiplexes pad + memcard on the same port.
    pub fn attach_memcard_port1(&mut self, initial_bytes: Vec<u8>) {
        let card = if initial_bytes.len() == crate::pad::MEMCARD_SIZE {
            crate::pad::MemoryCard::from_bytes(initial_bytes)
        } else {
            crate::pad::MemoryCard::new()
        };
        // Preserve any existing pad.
        let pad = std::mem::take(self.sio0.port1_mut()).into_pad();
        let mut device = crate::pad::PortDevice::empty().with_memcard(card);
        if let Some(p) = pad {
            device = device.with_pad(p);
        }
        self.sio0.attach_port1(device);
    }

    /// Splice in the two fields a save-state load deliberately leaves
    /// blank -- the BIOS image and the mounted disc -- from `donor`, a
    /// `Bus` the frontend already had to freshly construct (via its
    /// normal per-`GameKind` boot path) in order to know which BIOS
    /// bytes and which disc image belong to this save. Neither field
    /// is serialized (see the `#[serde(skip)]` docs on
    /// [`Bus`]'s `bios` field and on [`crate::cdrom::CdRom`]'s `disc`
    /// field), so a restored `Bus` is unusable until this runs.
    ///
    /// Takes `donor` by `&mut` to move the disc out of it rather than
    /// clone a potentially 700+ MB image; `donor` is left with no
    /// disc mounted afterward and should be discarded by the caller.
    pub fn restore_excluded_from(&mut self, donor: &mut Bus) {
        self.bios = donor.bios.clone();
        self.cdrom
            .restore_disc_for_savestate(donor.cdrom.take_disc());
    }

    /// Overwrite the contents of the card on port 1 with `bytes` (the player's `.mcd` file, 128
    /// KiB) without disturbing a transaction under way, or attach one holding them when there
    /// is none. Any other length leaves the port alone. Use after restoring a save state when
    /// the file, not the state, is the truth for the card.
    pub fn replace_memcard_port1_contents(&mut self, bytes: &[u8]) {
        let Ok(contents) = <&[u8; crate::pad::MEMCARD_SIZE]>::try_from(bytes) else {
            return;
        };
        match self.sio0.port1_mut().memcard_mut() {
            Some(card) => card.replace_contents(contents),
            None => self.attach_memcard_port1(bytes.to_vec()),
        }
    }

    /// Remove any memory card from port 1 while preserving the pad.
    pub fn detach_memcard_port1(&mut self) {
        let device = std::mem::take(self.sio0.port1_mut()).without_memcard();
        self.sio0.attach_port1(device);
    }

    /// Snapshot the port-1 memcard bytes for persistence. `None`
    /// when there's no card on port 1 or the card hasn't been
    /// written since load.
    pub fn memcard_port1_snapshot(&mut self) -> Option<Vec<u8>> {
        let card = self.sio0.port1_mut().memcard_mut()?;
        if !card.is_dirty() {
            return None;
        }
        let bytes = card.as_bytes().to_vec();
        card.clear_dirty();
        Some(bytes)
    }

    /// Update the buttons currently held on the port-1 controller.
    /// Called by the frontend each frame from the keyboard state.
    pub fn set_port1_buttons(&mut self, buttons: crate::pad::ButtonState) {
        self.sio0.set_port1_buttons(buttons);
    }

    /// Enable/disable the slow original-controller (SCPH-1200) timing model on
    /// SIO0. When on, a guest poll that clocks bytes without waiting for each
    /// `/ACK` pulse desyncs, reproducing the hardware failure headlessly.
    pub fn set_slow_pad(&mut self, slow: bool) {
        self.sio0.set_slow_pad(slow);
    }

    /// Replace the pad's `/ACK` delay and pulse width, in CPU cycles; `None` keeps
    /// the measured per-byte value. See [`Sio0::set_pad_ack_timing`].
    pub fn set_pad_ack_timing(&mut self, delay: Option<u64>, pulse: Option<u64>) {
        self.sio0.set_pad_ack_timing(delay, pulse);
    }

    /// Update the analog-stick positions on the port-1
    /// controller. Each axis is `0..=255` with `0x80` = centre.
    /// No-op when no pad is attached to port 1. The stick values
    /// are only observed by games once the pad is in Analog mode
    /// (which they enter via the DualShock config protocol).
    pub fn set_port1_sticks(&mut self, right_x: u8, right_y: u8, left_x: u8, left_y: u8) {
        if let Some(pad) = self.sio0.port1_mut().pad_mut() {
            pad.set_sticks(right_x, right_y, left_x, left_y);
        }
    }

    /// Simulate pressing the port-1 DualShock Analog button.
    /// Returns `true` when the pad accepted the toggle.
    pub fn press_port1_analog_button(&mut self) -> bool {
        self.sio0.port1_mut().press_analog_button()
    }

    /// Force the port-1 DualShock into Analog mode without toggling
    /// back to Digital if it is already Analog.
    pub fn force_port1_analog_mode(&mut self) -> bool {
        self.sio0.port1_mut().force_analog_mode()
    }

    /// Whether the game has locked the port-1 pad's analog mode.
    pub fn port1_analog_locked(&self) -> bool {
        self.sio0
            .port1()
            .pad()
            .is_some_and(|pad| pad.analog_locked())
    }

    /// What the port-1 controller is holding now, buttons and sticks, as an
    /// input-tape sample; `None` with no pad attached.
    pub fn port1_pad_sample(&self) -> Option<crate::input_tape::PadSample> {
        self.sio0.port1().pad().map(|pad| {
            let (buttons, right_x, right_y, left_x, left_y) = pad.held_input();
            crate::input_tape::PadSample {
                buttons,
                right_x,
                right_y,
                left_x,
                left_y,
            }
        })
    }

    /// Current port-1 pad mode, if a pad is attached.
    pub fn port1_pad_mode(&self) -> Option<crate::pad::PadMode> {
        self.sio0.port1().pad().map(|pad| pad.mode())
    }

    /// Snapshot of the port-1 DualShock vibration-motor state:
    /// `(small_on, big_strength)` where `small_on` is a binary
    /// on/off and `big_strength` is 0..=255. Returns `(false, 0)`
    /// when no pad is attached to port 1. Frontend drives host
    /// haptics from this each frame.
    pub fn port1_motor_state(&self) -> (bool, u8) {
        self.sio0
            .port1()
            .pad()
            .map(|p| p.motor_state())
            .unwrap_or((false, 0))
    }

    /// Histogram of pad command bytes observed on port 1 since boot.
    /// `None` when no controller is attached.
    pub fn port1_pad_command_histogram(&self) -> Option<&[u32; 256]> {
        self.sio0.port1().pad().map(|p| p.command_histogram())
    }

    /// Recent pad command bytes seen on port 1, oldest first.
    pub fn port1_pad_recent_commands(&self) -> Vec<u8> {
        self.sio0
            .port1()
            .pad()
            .map(|p| p.recent_commands())
            .unwrap_or_default()
    }

    /// Histogram of memory-card command bytes observed on port 1.
    pub fn port1_memcard_command_histogram(&self) -> Option<&[u32; 256]> {
        self.sio0.port1().memcard().map(|m| m.command_histogram())
    }

    /// Recent memory-card protocol events seen on port 1.
    pub fn port1_memcard_recent_events(&self) -> Vec<crate::pad::MemcardEvent> {
        self.sio0
            .port1()
            .memcard()
            .map(|m| m.recent_events())
            .unwrap_or_default()
    }

    /// Histogram of transaction-leading bytes seen on SIO0 port 1.
    pub fn port1_first_byte_histogram(&self) -> &[u32; 256] {
        self.sio0.port1().first_byte_histogram()
    }

    /// Recent transaction-leading bytes seen on SIO0 port 1.
    pub fn port1_recent_first_bytes(&self) -> Vec<u8> {
        self.sio0.port1().recent_first_bytes()
    }

    /// Completed `0x42` poll transactions on port 1 since power-on. This is
    /// the guest's input clock, not the host's: it advances once per pad read
    /// however long the game took to get there. Poll-bound input tapes
    /// (`PXITAPE2`) index off it so a replay follows the same route whatever
    /// the frame rate.
    /// Sectors the CD controller read that software never collected. See
    /// [`crate::cdrom::CdRom::dropped_sectors`].
    pub fn cdrom_dropped_sectors(&self) -> u64 {
        self.cdrom.dropped_sectors()
    }

    /// Disc positions of the first and last dropped sector.
    pub fn cdrom_dropped_lba_range(&self) -> (u32, u32) {
        self.cdrom.dropped_lba_range()
    }

    /// Arms a stop on the guest's debug console (0x1F802080): once a complete
    /// line begins with any of `prefixes`, [`Bus::console_watch_hit`] returns
    /// it. A line start, not a substring, so an intermediate line that merely
    /// mentions a verdict cannot end the run.
    pub fn watch_debug_console(&mut self, prefixes: Vec<Vec<u8>>) {
        self.console_watch = Some(ConsoleWatch::new(prefixes));
    }

    /// The first complete console line that began with a watched prefix.
    pub fn console_watch_hit(&self) -> Option<&[u8]> {
        self.console_watch.as_ref().and_then(|w| w.hit.as_deref())
    }

    /// Number of controller polls port 1 has completed, for pacing input
    /// replay against the guest rather than the host clock.
    pub fn port1_completed_polls(&self) -> u64 {
        self.sio0
            .port1()
            .pad()
            .map(|p| p.completed_polls())
            .unwrap_or(0)
    }

    /// Recent completed `0x42` poll transactions seen on port 1.
    pub fn port1_recent_polls(&self) -> Vec<crate::pad::PollSnapshot> {
        self.sio0
            .port1()
            .pad()
            .map(|p| p.recent_polls())
            .unwrap_or_default()
    }

    /// Plug a digital controller into port 2. Used by two-player
    /// several commercial games.
    /// SIO0 already multiplexes port 1 / port 2 internally via
    /// the CTRL.SLOT bit -- games switch between them per poll.
    pub fn attach_digital_pad_port2(&mut self) {
        let old = std::mem::take(self.sio0.port2_mut());
        let memcard = old.into_memcard();
        let mut device = crate::pad::PortDevice::empty().with_pad(crate::pad::DigitalPad::new());
        if let Some(card) = memcard {
            device = device.with_memcard(card);
        }
        self.sio0.attach_port2(device);
    }

    /// Plug an original digital-only controller into port 2.
    pub fn attach_original_digital_pad_port2(&mut self) {
        let old = std::mem::take(self.sio0.port2_mut());
        let memcard = old.into_memcard();
        let mut device =
            crate::pad::PortDevice::empty().with_pad(crate::pad::DigitalPad::new_digital_only());
        if let Some(card) = memcard {
            device = device.with_memcard(card);
        }
        self.sio0.attach_port2(device);
    }

    /// Unplug the controller from port 2 while preserving its memory card.
    pub fn detach_pad_port2(&mut self) {
        let device = std::mem::take(self.sio0.port2_mut()).without_pad();
        self.sio0.attach_port2(device);
    }

    /// Plug a memory card into port 2. Same semantics as
    /// [`Bus::attach_memcard_port1`].
    pub fn attach_memcard_port2(&mut self, initial_bytes: Vec<u8>) {
        let card = if initial_bytes.len() == crate::pad::MEMCARD_SIZE {
            crate::pad::MemoryCard::from_bytes(initial_bytes)
        } else {
            crate::pad::MemoryCard::new()
        };
        let pad = std::mem::take(self.sio0.port2_mut()).into_pad();
        let mut device = crate::pad::PortDevice::empty().with_memcard(card);
        if let Some(p) = pad {
            device = device.with_pad(p);
        }
        self.sio0.attach_port2(device);
    }

    /// Remove any memory card from port 2 while preserving the pad.
    pub fn detach_memcard_port2(&mut self) {
        let device = std::mem::take(self.sio0.port2_mut()).without_memcard();
        self.sio0.attach_port2(device);
    }

    /// Snapshot the port-2 memcard bytes for persistence. `None`
    /// when there's no card on port 2 or the card hasn't been
    /// written since load.
    pub fn memcard_port2_snapshot(&mut self) -> Option<Vec<u8>> {
        let card = self.sio0.port2_mut().memcard_mut()?;
        if !card.is_dirty() {
            return None;
        }
        let bytes = card.as_bytes().to_vec();
        card.clear_dirty();
        Some(bytes)
    }

    /// Update the buttons currently held on the port-2 controller.
    pub fn set_port2_buttons(&mut self, buttons: crate::pad::ButtonState) {
        self.sio0.set_port2_buttons(buttons);
    }

    /// Update the analog-stick positions on the port-2 controller.
    pub fn set_port2_sticks(&mut self, right_x: u8, right_y: u8, left_x: u8, left_y: u8) {
        if let Some(pad) = self.sio0.port2_mut().pad_mut() {
            pad.set_sticks(right_x, right_y, left_x, left_y);
        }
    }

    /// Force the port-2 DualShock into Analog mode.
    pub fn force_port2_analog_mode(&mut self) -> bool {
        self.sio0.port2_mut().force_analog_mode()
    }

    /// Whether the game has locked the port-2 pad's analog mode.
    pub fn port2_analog_locked(&self) -> bool {
        self.sio0
            .port2()
            .pad()
            .is_some_and(|pad| pad.analog_locked())
    }

    /// Current port-2 pad mode, if a pad is attached.
    pub fn port2_pad_mode(&self) -> Option<crate::pad::PadMode> {
        self.sio0.port2().pad().map(|pad| pad.mode())
    }

    /// Port-2 DualShock motor state. Mirrors
    /// [`Bus::port1_motor_state`].
    pub fn port2_motor_state(&self) -> (bool, u8) {
        self.sio0
            .port2()
            .pad()
            .map(|p| p.motor_state())
            .unwrap_or((false, 0))
    }

    /// Internal: log one HLE BIOS call. Called from the HLE dispatcher.
    pub(crate) fn hle_bios_log_call(&mut self, table: crate::hle_bios::Table, func: u8) {
        let idx = match table {
            crate::hle_bios::Table::A => 0,
            crate::hle_bios::Table::B => 1,
            crate::hle_bios::Table::C => 2,
            crate::hle_bios::Table::Kernel => return,
        };
        self.hle_bios_calls[idx][func as usize] =
            self.hle_bios_calls[idx][func as usize].saturating_add(1);
        if crate::env_flag!("PSOXIDE_TRACE_HLE_BIOS") {
            eprintln!("[hle-bios] {table:?}({func:02x}h)");
        }
    }

    /// Internal: remember the first stubbed or unimplemented call of each
    /// BIOS function, and say so on stderr the first time an unimplemented
    /// one is reached.
    /// Note a B(51h) Krom2RawAdd request (diagnostic).
    pub(crate) fn hle_font_request(&mut self, code: u32) {
        self.hle_font_requests.insert(code as u16);
    }

    /// Shift-JIS codes requested through B(51h) so far.
    pub fn hle_font_requests(&self) -> &std::collections::BTreeSet<u16> {
        &self.hle_font_requests
    }

    pub(crate) fn hle_bios_record_call(
        &mut self,
        table: crate::hle_bios::Table,
        func: u8,
        outcome: crate::hle_bios::Outcome,
        args: [u32; 4],
        ra: u32,
    ) {
        if let Some(record) = self
            .hle_bios_records
            .iter_mut()
            .find(|record| record.table == table && record.func == func)
        {
            record.count = record.count.saturating_add(1);
            return;
        }
        let record = crate::hle_bios::CallRecord {
            table,
            func,
            name: crate::hle_bios::function_name(table, func),
            outcome,
            args,
            ra,
            cycle: self.cycles,
            count: 1,
        };
        if outcome == crate::hle_bios::Outcome::Unimplemented {
            eprintln!("[hle-bios] unimplemented {record}");
        }
        self.hle_bios_records.push(record);
    }

    /// Internal: remember the patch routines decoded after a B(56h)/B(57h)
    /// call. A call followed by nothing documented is kept as
    /// `unrecognised:<ra>` and reported on stderr.
    pub(crate) fn hle_bios_record_patch(&mut self, found: &[crate::hle_patch::Routine], ra: u32) {
        let names: Vec<String> = if found.is_empty() {
            eprintln!("[hle-bios] unrecognised kernel patch routine at ra={ra:#010x}");
            vec![format!("unrecognised:{ra:08x}")]
        } else {
            found
                .iter()
                .map(|routine| routine.name().to_string())
                .collect()
        };
        for name in names {
            if !self.hle_bios_patches.iter().any(|(n, _)| *n == name) {
                self.hle_bios_patches.push((name, ra));
            }
        }
    }

    /// Kernel patch routines seen at B(56h)/B(57h) call sites, as
    /// `(name, $ra)` in first-seen order, named by
    /// [`crate::hle_patch::Routine::name`] or `unrecognised:<ra>`.
    pub fn hle_bios_patches(&self) -> &[(String, u32)] {
        &self.hle_bios_patches
    }

    /// Stubbed and unimplemented HLE BIOS calls seen so far, one record per
    /// function in first-call order.
    pub fn hle_bios_records(&self) -> &[crate::hle_bios::CallRecord] {
        &self.hle_bios_records
    }

    /// First unimplemented HLE BIOS call, if any.
    pub fn hle_bios_first_unimplemented(&self) -> Option<&crate::hle_bios::CallRecord> {
        self.hle_bios_records
            .iter()
            .find(|record| record.outcome == crate::hle_bios::Outcome::Unimplemented)
    }

    /// Make unimplemented HLE BIOS calls stop the CPU (see
    /// [`crate::cpu::ExecutionError::HleUnimplemented`]).
    pub fn set_hle_strict(&mut self, strict: bool) {
        self.hle_strict = strict;
    }

    /// Whether unimplemented HLE BIOS calls stop the CPU.
    pub fn hle_strict(&self) -> bool {
        self.hle_strict
    }

    /// The bus's own scalar timing state, named, for state-comparison tests.
    #[doc(hidden)]
    pub fn debug_state_scalars(&self) -> Vec<(&'static str, u64)> {
        let [q0, q1, q2, q3] = self.write_queue;
        vec![
            ("data_bus_latch", u64::from(self.data_bus_latch)),
            ("cycles", self.cycles),
            ("spu_sample_deadline", self.spu_sample_deadline),
            (
                "ram_write_buffer_ready_cycle",
                self.ram_write_buffer_ready_cycle,
            ),
            ("dram_refresh_deadline", self.dram_refresh_deadline),
            ("last_cpu_ram_access_cycle", self.last_cpu_ram_access_cycle),
            ("code_fill_busy_until", self.code_fill_busy_until),
            ("code_stream_active", u64::from(self.code_stream_active)),
            ("code_stream_next", u64::from(self.code_stream_next)),
            ("code_stream_end", u64::from(self.code_stream_end)),
            ("code_stream_next_ready", self.code_stream_next_ready),
            (
                "code_fetch_on_ram_bus",
                u64::from(self.code_fetch_on_ram_bus),
            ),
            ("last_fetch_hit", u64::from(self.last_fetch_hit)),
            (
                "ram_load_from_cached_code",
                u64::from(self.ram_load_from_cached_code),
            ),
            ("write_queue0", q0),
            ("write_queue1", q1),
            ("write_queue2", q2),
            ("write_queue3", q3),
            ("last_post_op_cycle", self.last_post_op_cycle),
            ("cc_dma_hits", self.cc_dma_hits),
            (
                "gpu_dma_waiting_for_request",
                u64::from(self.gpu_dma_waiting_for_request),
            ),
            ("gpu_list_ram_next", self.gpu_list_ram_next),
            (
                "list_walk_active",
                u64::from(self.experimental_gpu_list.is_some()),
            ),
            ("block_run_gpu", u64::from(self.dma_block_runs[0].is_some())),
            ("block_run_spu", u64::from(self.dma_block_runs[1].is_some())),
            (
                "scratchpad",
                self.scratchpad
                    .iter()
                    .fold(0u64, |h, b| h.wrapping_mul(0x100_0000_01b3) ^ u64::from(*b)),
            ),
            (
                "io",
                self.io
                    .iter()
                    .fold(0u64, |h, b| h.wrapping_mul(0x100_0000_01b3) ^ u64::from(*b)),
            ),
        ]
    }

    /// The transfers in flight on the bus, for state-comparison tests.
    #[doc(hidden)]
    pub fn debug_transfers(&self) -> String {
        format!("{:?} {:?}", self.experimental_gpu_list, self.dma_block_runs)
    }

    /// The DMA controller, for state-comparison tests.
    #[doc(hidden)]
    pub fn debug_dma(&self) -> &Dma {
        &self.dma
    }

    /// The second serial port, for state-comparison tests.
    #[doc(hidden)]
    pub fn debug_sio1(&self) -> &Sio1 {
        &self.sio1
    }

    /// Side-effect-free DMA register read (DPCR/DICR/channel regs).
    /// Diagnostic only; used by the BIOS census probe.
    pub fn debug_dma_read32(&self, phys: u32) -> u32 {
        self.dma.read32(phys)
    }

    /// Snapshot of HLE BIOS call counts: `[A, B, C]` tables × 256
    /// function slots. Diagnostic only.
    pub fn hle_bios_call_counts(&self) -> [[u32; 256]; 3] {
        self.hle_bios_calls
    }

    /// True when `phys` sits inside the MMIO window at `0x1F80_1000..0x1F80_2000`.
    /// Used to filter trace recording -- RAM / BIOS fetches are out of scope.
    #[inline]
    fn is_mmio(phys: u32) -> bool {
        (memory::io::BASE..memory::io::BASE + memory::io::SIZE as u32).contains(&phys)
    }

    /// Record an MMIO access in the ring buffer when tracing is enabled.
    /// Call sites stay cfg-free; the inner record() is a no-op otherwise.
    #[inline]
    fn trace_mmio(&mut self, kind: MmioKind, phys: u32, value: u32) {
        if Self::is_mmio(phys) {
            self.mmio_trace.record(self.cycles, kind, phys, value);
        }
    }

    /// Advance the SIO0 byte/ACK timers to the current bus cycle,
    /// forward any newly latched controller IRQ to `I_STAT`, and
    /// (re)schedule [`EventSlot::Sio0`] for whatever deadline is
    /// next pending. With the scheduler firing the wake-up, the
    /// per-instruction poll is no longer needed -- `Bus::tick`
    /// dropped its `service_sio0` call. Read paths still call
    /// this synchronously so a load that happens between the
    /// branch tests sees a deadline that's already due.
    fn service_sio0(&mut self) {
        self.sio0.tick(self.cycles);
        if self.sio0.take_pending_irq() {
            self.irq.raise(IrqSource::Controller);
        }
        self.reschedule_sio0_event();
    }

    /// (Re)plant the [`EventSlot::Sio0`] entry on the scheduler so
    /// the next deadline (transfer / ack / ack-end) wakes us up
    /// without us polling every instruction. Cancels any prior
    /// pending Sio0 event when SIO0 has gone idle.
    fn reschedule_sio0_event(&mut self) {
        if let Some(deadline) = self.sio0.next_deadline() {
            let delta = deadline.saturating_sub(self.cycles);
            self.scheduler
                .schedule(crate::scheduler::EventSlot::Sio0, self.cycles, delta);
        } else {
            self.scheduler.cancel(crate::scheduler::EventSlot::Sio0);
        }
    }

    /// Cycle count at which the next VBlank is scheduled to fire.
    /// Exposed for diagnostics / the HUD. Reads through to the
    /// scheduler, which is the source of truth since Phase 5a.
    pub fn next_vblank_cycle(&self) -> u64 {
        self.scheduler
            .target(crate::scheduler::EventSlot::VBlank)
            .unwrap_or(u64::MAX)
    }

    /// Advance the cycle counter by `n` cycles and run any scheduled
    /// peripheral events that have come due. Called once per
    /// instruction from `Cpu::step` (charging BIAS before the opcode).
    ///
    /// CDROM is deliberately NOT processed here -- only at
    /// `drain_scheduler_events_post_op`, which the CPU calls at
    /// branch-delay-slot boundaries. The controller's interrupt then lands
    /// at the end of a delay slot rather than after every instruction;
    /// servicing it on every cycle tick moves the ACK one or two
    /// instructions earlier, enough for a CDROM-polling spin-wait (a
    /// commercial title's ReadTOC-ACK wait) to see a different register
    /// byte and leave its loop early. Pinned by the compat hashes; the
    /// console's exact interrupt-to-instruction alignment is unmeasured.
    #[inline]
    pub fn tick(&mut self, n: u32) {
        self.advance_cycles(n);
        self.drain_scheduler_events_without_cdr_dma();
        // SIO0 used to be polled here (every instruction).
        // It's now woken up by `EventSlot::Sio0` from the scheduler
        // -- see `drain_scheduler_events_inner`. Read paths still
        // call `service_sio0` synchronously so MMIO loads observe
        // any deadline that's already due.
    }

    /// Public entry point that the CPU calls between the opcode's
    /// `add_cycles` (memory-access charges) and the delay-slot IRQ
    /// check. Ensures any scheduler event whose target was crossed
    /// DURING the opcode (not just at the BIAS tick that starts the
    /// instruction) raises its IRQ bit in time for the same step's
    /// exception dispatch.
    pub fn drain_scheduler_events_post_op(&mut self) {
        if self.limits.pending() {
            self.maybe_activate_limits();
        }
        // Advance timer state to `now` once per branch boundary so
        // any IRQ that would have fired between the last branchTest
        // and this one lands in `I_STAT` in time for the same
        // step's exception dispatch. Per-instruction `Bus::tick`
        // doesn't touch timers anymore; this is the only path that
        // matters for IRQ visibility. Skipped while
        // no timer can cross anything (`Timers::quiet_until`): the next
        // advance covers the interval with exactly the same result.
        self.last_post_op_cycle = self.cycles;
        if self.cycles >= self.timers.quiet_until() {
            self.service_timers();
        }
        self.drain_scheduler_events();
        // Past the drive's idle bound a tick has something to do; before it
        // the tick is a no-op ([`CdRom::idle_until`]).
        if self.cycles > self.cdrom.idle_until() {
            let cdrom_irq_pending =
                self.irq.stat() & self.irq.mask() & (1 << (IrqSource::Cdrom as u32)) != 0;
            if self
                .cdrom
                .tick_with_irq_pending(self.cycles, cdrom_irq_pending)
                && self.cdrom.should_wake_cpu()
            {
                self.irq.raise(IrqSource::Cdrom);
            }
        }
        // SIO0 wake-up comes from the scheduler dispatch above
        // (`EventSlot::Sio0` in `drain_scheduler_events_inner`),
        // not from a separate poll. The `take_due` walk is
        // strict-greater-than, so events that were due as of
        // `now` will fire at the next branch boundary; SIO0's timing
        // tolerance is well within that window.
    }

    /// Walk every scheduler slot whose deadline has passed and
    /// dispatch its handler. One queue drives DMA / CDROM / SPU / MDEC /
    /// SIO completions.
    ///
    /// DMA channel completions all funnel through the shared
    /// `Dma` IRQ line: each per-channel slot clears CHCR bit 24
    /// and records a master-edge if the channel's DICR bit is
    /// armed. One IRQ raise covers any number of simultaneous
    /// completions this tick.
    ///
    /// Slots we haven't migrated yet (CDROM, VBlank, SPU, SIO,
    /// MDEC) will never appear here because no subsystem schedules
    /// them -- the legacy timers still own those. Each migration
    /// replaces a legacy timer with `scheduler.schedule(...)` and
    /// adds a `match` arm here.
    #[inline]
    fn drain_scheduler_events_without_cdr_dma(&mut self) {
        self.drain_scheduler_events_inner(false, false);
    }

    fn drain_scheduler_events(&mut self) {
        self.drain_scheduler_events_inner(true, true);
    }

    /// The early-out runs every instruction; keep it inlinable and the
    /// dispatch body out of line.
    #[inline]
    fn drain_scheduler_events_inner(&mut self, include_cdr_dma: bool, include_sio: bool) {
        // SPU clock edges are inclusive, unlike the legacy strict DMA slots.
        // Its existing serialized deadline also works for older saves that
        // never scheduled SpuMix. Frontends only drain the produced samples.
        if self.cycles < self.scheduler.lowest_target().min(self.spu_sample_deadline) {
            return;
        }
        self.drain_due_scheduler_events(include_cdr_dma, include_sio);
    }

    /// The GPU side of a VBlank edge scheduled for cycle `edge`: the field
    /// flag flips and the vertical blank, during which GPUSTAT bit 31 reads 0,
    /// begins; it ends with the frame's last scanline.
    fn vblank_field_edge(&mut self, edge: u64) {
        use crate::scheduler::EventSlot;
        self.gpu.toggle_vblank_field();
        self.gpu.begin_vblank();
        let hsync = self.hsync_cycles;
        let blank = crate::timers::vblank_lines(self.vblank_period / hsync.max(1)) * hsync;
        self.scheduler.schedule(EventSlot::VBlankEnd, edge, blank);
    }

    #[inline(never)]
    fn drain_due_scheduler_events(&mut self, include_cdr_dma: bool, include_sio: bool) {
        self.gpu_quiet_until = 0;
        use crate::scheduler::EventSlot;
        let now = self.cycles;
        self.run_spu_to_current_cycle();
        let mut dma_edge = false;
        // NOTE: `service_timers()` is intentionally NOT called here.
        // This function runs from the per-instruction `Bus::tick`
        // path (via `drain_scheduler_events_without_cdr_dma`); the
        // whole point of the lazy refactor is to avoid touching
        // timer state on every instruction. The branch-boundary
        // drain (`drain_scheduler_events_post_op`) advances timers
        // before doing anything else, which is enough to keep
        // timer IRQs firing at parity-relevant cycles.

        // Root counters fire when the cycle count reaches their target,
        // before the strict slot queue is walked. VBlank is a
        // root-counter-style event, so handle it inclusively here instead
        // of via `take_due`'s generic `target < now` rule.
        // Advance the lazy timer bank while the old VBlank target is still
        // installed. Timer 1 sync modes must cross/reset at that edge; doing
        // this after rescheduling loses the boundary entirely.
        if self
            .scheduler
            .target(EventSlot::VBlank)
            .is_some_and(|target| target <= now)
        {
            self.service_timers();
        }
        while let Some(target) = self
            .scheduler
            .take_slot_due_inclusive(EventSlot::VBlank, now)
        {
            self.irq.raise(IrqSource::VBlank);
            self.vblank_field_edge(target);
            self.timers.notify_vblank();
            self.scheduler
                .schedule(EventSlot::VBlank, target, self.vblank_period);
        }

        // SIO0 IRQ delivery waits for the branch-boundary drain, not the
        // per-instruction BIAS tick. Processing due SIO targets from
        // `Bus::tick` can make I_STAT bit 7 visible a few instructions
        // early inside BIOS/game interrupt handlers (gate-pinned).
        if include_sio {
            while self
                .scheduler
                .take_slot_due_inclusive(EventSlot::Sio0, now)
                .is_some()
            {
                self.service_sio0();
                // If `service_sio0` chained a follow-up deadline
                // that's also already due (e.g. transfer → ack
                // within one dispatch), pick it up on the next
                // iteration. Otherwise the future deadline waits for
                // the next branch-test drain or an explicit SIO MMIO
                // read/write.
            }
        }

        let mut exclude_mask = 0u32;
        if !include_cdr_dma {
            exclude_mask |= 1 << EventSlot::CdDma.bit();
        }
        if !include_sio {
            exclude_mask |= 1 << EventSlot::Sio0.bit();
        }
        while let Some((slot, target)) = if exclude_mask == 0 {
            self.scheduler.take_due(now)
        } else {
            self.scheduler.take_due_excluding(now, exclude_mask)
        } {
            match slot {
                EventSlot::MdecInDma => {
                    if self.complete_dma_channel(0) {
                        dma_edge = true;
                    }
                }
                EventSlot::MdecOutDma => {
                    if crate::env_flag!("PSOXIDE_TRACE_MDEC_DMA") {
                        eprintln!(
                            "[mdec-dma] output due cycle={} target={target} ch0={:#010x} ch1={:#010x}",
                            self.cycles,
                            self.dma.channels[0].channel_control,
                            self.dma.channels[1].channel_control
                        );
                    }
                    if self.mdec.complete_dma_out() && self.complete_dma_channel(0) {
                        dma_edge = true;
                    }
                    if self.complete_dma_channel(1) {
                        dma_edge = true;
                    }
                }
                EventSlot::GpuDma => {
                    if self.complete_dma_channel(2) {
                        dma_edge = true;
                    }
                }
                EventSlot::CdDma => {
                    if self.complete_dma_channel(3) {
                        dma_edge = true;
                    }
                }
                EventSlot::SpuDma => {
                    self.spu.end_dma();
                    if self.complete_dma_channel(4) {
                        dma_edge = true;
                    }
                    self.service_spu_irq();
                }
                EventSlot::OtcDma => {
                    if self.complete_dma_channel(6) {
                        dma_edge = true;
                    }
                }
                EventSlot::VBlank => {
                    self.irq.raise(IrqSource::VBlank);
                    // Toggle GPUSTAT bit 31 (interlace / field flag)
                    // -- some BIOS and game code polls this instead
                    // of (or in addition to) the VBlank IRQ to detect
                    // frame boundaries.
                    self.vblank_field_edge(target);
                    // Tell the timer bank -- Timer 1 sync-mode-1
                    // resets its counter on this pulse.
                    self.timers.notify_vblank();
                    // Re-arm the next VBlank from the original
                    // target, not `now`. A 500K-cycle drain lag
                    // would otherwise accumulate drift every time.
                    self.scheduler
                        .schedule(EventSlot::VBlank, target, self.vblank_period);
                }
                EventSlot::VBlankEnd => self.gpu.end_vblank(),
                EventSlot::SpuMix => {
                    // No production path schedules this legacy slot. The
                    // inclusive sample deadline above owns the SPU clock.
                    self.run_spu_to_current_cycle();
                }
                // Not-yet-migrated slots. A subsystem scheduling one
                // of these today would silently do nothing; they're
                // listed so `match` stays exhaustive as migrations
                // roll in.
                EventSlot::Sio0
                | EventSlot::Sio1
                | EventSlot::CdResponse
                | EventSlot::CdSector
                | EventSlot::CdPlayStop
                | EventSlot::CdBufferReady
                | EventSlot::CdLid => {}
            }
        }
        // CDROM DMA completion is observed at the exact target boundary in
        // retail boot paths (the license-sector DMA lands here); the
        // compat hashes pin it. Keep the generic scheduler strict for the
        // other interrupt slots, but let CDR DMA finish on equality.
        if include_cdr_dma
            && self
                .scheduler
                .take_slot_due_inclusive(EventSlot::CdDma, now)
                .is_some()
            && self.complete_dma_channel(3)
        {
            dma_edge = true;
        }
        if dma_edge {
            self.irq.raise(IrqSource::Dma);
        }
    }

    /// Finalise a DMA channel's transfer: clear the start bit in
    /// CHCR and notify the DMA controller so it updates DICR and
    /// returns whether this channel's IRQ-enable bit caused the
    /// shared `IrqSource::Dma` line to transition high. Caller
    /// raises that IRQ once per tick if any channel was on the
    /// edge.
    /// Clocks a CD DMA of `words` words keeps the CPU off the bus. hwtest
    /// v2.1 on a console: 512 words (2048 bytes) and 585 words (2340) leave 64
    /// loads or stores 34.9k and 39.9k clocks late, the same at single and
    /// double speed: 68.3 clocks a word, the drive port's word-read cost.
    fn cd_dma_clocks(words: u32) -> u64 {
        u64::from(words) * 683 / 10
    }

    /// Slot of a channel in [`Bus::dma_block_runs`].
    fn dma_block_run_slot(ch: usize) -> Option<usize> {
        match ch {
            2 => Some(0),
            4 => Some(1),
            _ => None,
        }
    }

    /// Note a just-kicked GPU or SPU transfer that finishes `cycles` from
    /// now. Only sync mode 1 counts blocks.
    fn begin_dma_block_run(&mut self, ch: usize, cycles: u64) {
        let Some(slot) = Self::dma_block_run_slot(ch) else {
            return;
        };
        let channel = self.dma.channels[ch];
        self.dma_block_runs[slot] = None;
        if (channel.channel_control >> 9) & 3 != 1 {
            return;
        }
        let count = (channel.block_control >> 16) as u16;
        self.dma_block_runs[slot] = Some(DmaBlockRun {
            start: self.cycles,
            end: self.cycles + cycles,
            blocks: if count == 0 {
                0x1_0000
            } else {
                u32::from(count)
            },
            block_words: channel.block_control & 0xffff,
            madr: channel.base,
            backward: (channel.channel_control >> 1) & 1 != 0,
            count,
        });
    }

    /// Bring MADR and BCR's block count of the in-flight GPU and SPU block
    /// transfers up to the current clock. Called before software touches the
    /// DMA registers. A transfer whose CHCR start bit software has cleared is
    /// over: the registers stay where the last settle left them.
    fn settle_dma_block_runs(&mut self) {
        for slot in 0..2 {
            let Some(run) = self.dma_block_runs[slot] else {
                continue;
            };
            let ch = if slot == 0 { 2 } else { 4 };
            if self.dma.channels[ch].channel_control & (1 << 24) == 0 {
                self.dma_block_runs[slot] = None;
                continue;
            }
            let done = if self.cycles >= run.end {
                run.blocks
            } else {
                let span = (run.end - run.start).max(1);
                (self.cycles.saturating_sub(run.start) * u64::from(run.blocks) / span) as u32
            };
            Self::apply_dma_block_progress(&mut self.dma.channels[ch], &run, done);
        }
    }

    /// [`Bus::settle_dma_block_runs`] ahead of a register write. Software that
    /// reprograms a channel owns its registers from then on: the transfer it
    /// was running no longer moves them.
    fn settle_dma_block_runs_for_write(&mut self, phys: u32) {
        self.settle_dma_block_runs();
        let channel = ((phys - Dma::BASE) / Dma::STRIDE) as usize;
        if let Some(slot) = Self::dma_block_run_slot(channel) {
            self.dma_block_runs[slot] = None;
        }
    }

    fn apply_dma_block_progress(
        channel: &mut crate::dma::DmaChannel,
        run: &DmaBlockRun,
        done: u32,
    ) {
        let bytes = done.wrapping_mul(run.block_words).wrapping_mul(4);
        channel.base = if run.backward {
            run.madr.wrapping_sub(bytes)
        } else {
            run.madr.wrapping_add(bytes)
        } & 0x00ff_ffff;
        let left = u32::from(run.count).wrapping_sub(done) & 0xffff;
        channel.block_control = (channel.block_control & 0xffff) | (left << 16);
    }

    fn complete_dma_channel(&mut self, ch: usize) -> bool {
        if let Some(slot) = Self::dma_block_run_slot(ch) {
            if let Some(run) = self.dma_block_runs[slot].take() {
                if self.dma.channels[ch].channel_control & (1 << 24) != 0 {
                    Self::apply_dma_block_progress(&mut self.dma.channels[ch], &run, run.blocks);
                }
            }
        }
        if let Some(start) = self.dma_active_since.get_mut(ch).and_then(Option::take) {
            self.dma_busy_cycles[ch] =
                self.dma_busy_cycles[ch].saturating_add(self.cycles.saturating_sub(start));
        }
        if ch == 6 {
            // OTC direction/decrement is hardwired to bit 1; both manual
            // trigger and busy clear when the transfer completes.
            self.dma.channels[ch].channel_control = 1 << 1;
        } else if ch == 3 {
            // The manual trigger clears with the start bit (hwtest v2.1:
            // CHCR reads 0 once a CD transfer is over).
            self.dma.channels[ch].channel_control &= !((1 << 24) | (1 << 28));
        } else {
            self.dma.channels[ch].channel_control &= !(1 << 24);
        }
        self.dma.notify_channel_done(ch)
    }

    /// Advance the cycle counter without running peripheral schedulers.
    /// Used by load/store opcodes to charge the per-data-access cycle.
    /// VBlank / DMA6 / CDROM schedulers still see the accumulated cycle
    /// count when `tick()` runs at end of instruction, and the branch
    /// boundary observes the post-BIAS, post-data-access total. Timers see
    /// every cycle so their counters are always a function of the current
    /// cycle count.
    pub fn add_cycles(&mut self, n: u32) {
        self.advance_cycles(n);
    }

    /// Charge root-counter MMIO read wait states while latching only the
    /// selected counter. The public timer program observes exactly the
    /// software instructions between two reads of the same counter
    /// (1000 -> 1011), while another counter still measures the complete
    /// three-cycle MMIO transaction in the independent access-time program.
    /// VBlank, DMA, the other root counters, and the global CPU clock continue
    /// to advance normally.
    pub(crate) fn add_root_counter_read_stalls(&mut self, addr: u32, n: u32) {
        self.service_timers();
        self.timers.hold_counter_for_read(to_physical(addr), n);
        self.advance_cycles(n);
    }

    /// CPU data-read stall cycles beyond the instruction's one-cycle issue.
    /// Bus clients such as DMA use the raw read/write methods and therefore
    /// do not accidentally pay CPU pipeline costs.
    #[inline]
    pub(crate) fn cpu_read_stalls(&mut self, virt: u32, width: AccessWidth) -> u32 {
        self.thaw_limits_for_io(virt);
        let phys = to_physical(virt);
        // Main RAM first: most loads, and none of the external-bus cases
        // below apply to it.
        if phys < memory::ram::MIRROR_END {
            return self.ram_read_stalls(virt);
        }
        // Root-counter reads use the same three-cycle total (one issue + two
        // wait) measured for the other internal MMIO registers by the public
        // access-time suite. The external buses cost what their delay
        // registers say: through warm code 64 reads of EXP1 take exactly what
        // 64 BIOS ROM reads do, and EXP3 follows its own register (hwtest v2.1
        // records 0x1C0 to 0x1CB).
        let mut stalls = self.memory_control.read_stalls(virt, width);
        if (memory::io::BASE..memory::io::BASE + memory::io::SIZE as u32).contains(&phys) {
            // Internal register reads next to a streaming code fill give way
            // to it for a clock or two (hwtest v2.1 record 0x1BA: 32 GPUSTAT
            // reads through freshly evicted code took 284 clocks, 239 modelled
            // without this).
            let fill_wait = self.code_fill_busy_until.saturating_sub(self.cycles);
            stalls += fill_wait.min(CODE_FILL_MMIO_WAIT_CAP) as u32;
            // The core's own registers' wait overlaps the instructions behind
            // the load just as a RAM load's does (see `Cpu::hides_in_load_shadow`).
            let on_die = !(0x1f80_1800..0x1f80_1804).contains(&phys)
                && !(0x1f80_1c00..0x1f80_2000).contains(&phys);
            if on_die {
                self.ram_load_from_cached_code =
                    !self.code_fetch_on_ram_bus && self.cycles >= self.code_fill_busy_until;
            }
        }
        stalls
    }

    /// Clocks the CPU waits to start a main-RAM access while a list walk is
    /// moving, and the bookkeeping for the access after it. See
    /// [`GPU_LIST_RAM_ACCESS_SPACING`].
    #[inline(always)]
    fn gpu_list_ram_spacing_wait(&mut self) -> u32 {
        let wait = self.gpu_list_ram_next.saturating_sub(self.cycles);
        self.gpu_list_ram_next = self.cycles + wait + GPU_LIST_RAM_ACCESS_SPACING;
        wait as u32
    }

    /// Whether a block DMA into the GPU is streaming main RAM right now.
    #[inline(always)]
    fn gpu_block_dma_is_moving(&self) -> bool {
        match self.dma_block_runs[0] {
            Some(run) => {
                (run.start..run.end).contains(&self.cycles)
                    && self.dma.channels[2].channel_control & ((1 << 24) | 1) == (1 << 24) | 1
            }
            None => false,
        }
    }

    /// Whether the GPU linked-list DMA is walking nodes right now, as
    /// opposed to idle or parked on a GPU that cannot take the next word.
    /// Only a walk that is making progress competes with the CPU for main
    /// RAM.
    #[inline(always)]
    fn gpu_list_walk_is_moving(&mut self) -> bool {
        if self.experimental_gpu_list.is_none() {
            return false;
        }
        // Inside a known span the answer cannot change (see
        // `gpu_moving_until`).
        if self.cycles < self.gpu_moving_until && self.gpu_quiet_until != 0 {
            if VERIFY_BUS_CLOCK {
                let list = self.experimental_gpu_list.as_ref().expect("list");
                assert_eq!(
                    self.gpu_moving,
                    self.gpu_list_walk_is_moving_slow(list),
                    "cached walk-moving flag differs from the recomputation"
                );
            }
            return self.gpu_moving;
        }
        self.gpu_list_walk_is_moving_fill()
    }

    /// [`Bus::gpu_list_walk_is_moving`] on a cache miss: compute it and, when
    /// the walk state is known, remember it for the rest of the span.
    #[inline(never)]
    fn gpu_list_walk_is_moving_fill(&mut self) -> bool {
        let list = self.experimental_gpu_list.as_ref().expect("list");
        let moving = self.gpu_list_walk_is_moving_slow(list);
        if self.gpu_quiet_until > self.cycles {
            // A span of unchanged state ends at `gpu_quiet_until`.
            self.gpu_moving = moving;
            self.gpu_moving_until = self.gpu_quiet_until;
        } else if self.gpu_quiet_until != 0
            && self.gpu_quiet_until == self.cycles
            && self.gpu_quiet_zero_at == self.cycles
        {
            // Known not quiet, so only this cycle is covered.
            self.gpu_moving = moving;
            self.gpu_moving_until = self.cycles + 1;
        }
        moving
    }

    #[inline(never)]
    fn gpu_list_walk_is_moving_slow(&self, list: &ExperimentalGpuList) -> bool {
        if self.dma.channels[2].channel_control & (1 << 24) == 0 || !self.dma.is_channel_enabled(2)
        {
            return false;
        }
        if list.setup_cycles > 0 {
            true
        } else if list.need_header {
            self.gpu.dma_fifo_requests_node()
        } else if list.remaining > 0 {
            self.gpu_dma_overflow_drops || self.gpu.dma_fifo_has_room()
        } else {
            true
        }
    }

    /// [`Bus::cpu_read_stalls`] for a main-RAM address: the six-cycle
    /// access (`MemoryControl::read_stalls` answers six for every RAM
    /// width), code-fetch contention and the DRAM refresh wait.
    #[inline(always)]
    pub(crate) fn ram_read_stalls(&mut self, virt: u32) -> u32 {
        self.ram_load_from_cached_code =
            !self.code_fetch_on_ram_bus && self.cycles >= self.code_fill_busy_until;
        let mut stalls = self.ram_load_stalls_with_code_contention(6);
        if self.gpu_list_walk_is_moving() {
            stalls += self.gpu_list_ram_spacing_wait();
        } else if self.gpu_block_dma_is_moving() {
            stalls += GPU_BLOCK_RAM_READ_WAIT;
        }
        let access_gap = self.cycles.saturating_sub(self.last_cpu_ram_access_cycle);
        self.last_cpu_ram_access_cycle = self.cycles;
        let refresh_stall = if (0xa000_0000..0xc000_0000).contains(&virt) {
            if access_gap <= 16 {
                6
            } else {
                memory_timing::DRAM_REFRESH_UNCACHED_STALL_CYCLES
            }
        } else if access_gap == 8 {
            2
        } else {
            memory_timing::DRAM_REFRESH_CACHED_STALL_CYCLES
        };
        stalls.saturating_add(memory_timing::dram_refresh_wait(
            self.cycles,
            &mut self.dram_refresh_deadline,
            refresh_stall,
        ))
    }

    /// CPU store stalls beyond the instruction's one-cycle issue cost.
    ///
    /// The physical SCPH-9902 capture resolves cached and uncached main-RAM
    /// stores at two clocks each, while scratchpad stores remain one clock.
    /// Keep this separate from CPU reads: the external write buffer hides
    /// most of the read wait-state cost but still occupies one extra clock.
    #[inline]
    pub(crate) fn cpu_write_stalls(&mut self, virt: u32, width: AccessWidth) -> u32 {
        if to_physical(virt) < memory::ram::MIRROR_END && self.limits.on(crate::limits::RAM) {
            return 0;
        }
        if to_physical(virt) < memory::ram::MIRROR_END {
            self.ram_write_stalls(virt)
        } else if to_physical(virt) == crate::gpu::GP0_ADDR {
            self.queue_store()
        } else {
            self.memory_control.write_stalls(virt, width)
        }
    }

    /// [`Bus::cpu_write_stalls`] for a main-RAM address with the RAM limit
    /// oracle off: a write-buffer slot and the DRAM refresh wait.
    #[inline(always)]
    pub(crate) fn ram_write_stalls(&mut self, virt: u32) -> u32 {
        self.last_cpu_ram_access_cycle = self.cycles;
        let refresh_stall = if (0xa000_0000..0xc000_0000).contains(&virt) {
            memory_timing::DRAM_REFRESH_UNCACHED_STALL_CYCLES
        } else {
            memory_timing::DRAM_REFRESH_CACHED_STALL_CYCLES
        };
        let walk_wait = if self.gpu_list_walk_is_moving() {
            self.gpu_list_ram_spacing_wait()
        } else {
            0
        };
        self.queue_store().saturating_add(walk_wait).saturating_add(
            memory_timing::dram_refresh_wait(
                self.cycles,
                &mut self.dram_refresh_deadline,
                refresh_stall,
            ),
        )
    }

    /// A RAM load that has to share the bus with a code fetch.
    ///
    /// Two cases, both measured by hwtest v1.22 (see
    /// [`MemoryControl::code_data_contention_cycles`]). While a line fill is
    /// still streaming, the load waits for the fill to let go of the bus. And
    /// when the instruction itself was fetched from RAM uncached, the load is
    /// five wait clocks rather than six. Either way RAM_SIZE bit 7 adds one.
    #[inline(always)]
    fn ram_load_stalls_with_code_contention(&self, stalls: u32) -> u32 {
        let contention = self.memory_control.code_data_contention_cycles();
        let fill_wait = self.code_fill_busy_until.saturating_sub(self.cycles) as u32;
        if fill_wait > 0 {
            stalls + fill_wait + contention
        } else if self.code_fetch_on_ram_bus {
            stalls.saturating_sub(1) + contention
        } else {
            stalls
        }
    }

    /// Clocks to restart the pipeline after jumping out of a streamed line.
    const STREAM_RESTART_CYCLES: u32 = 2;

    /// Called with every fetch address before the fetch is costed; returns
    /// the clocks the core waits on a streaming line fill.
    ///
    /// The model, from hwtest v1.22 and the standing I-cache records, which
    /// read the same on a launch PAL console and an SCPH-9902:
    ///
    /// * A main-RAM fill delivers a word every two clocks. The missed word
    ///   arrives two clocks after the miss (one more if the fill starts
    ///   mid-line, two more for each word that has to come first), and the
    ///   core executes each word as it lands. Four words run in nine clocks
    ///   (`0x1C`: 2356 for 256 lines).
    /// * Falling off the end of the filled words costs nothing.
    /// * Jumping away waits for the fill to let go of the bus, then two
    ///   clocks to restart. A cold `jr; nop` leaf costs 8, 7 and 5 clocks
    ///   more than a warm one when entered at word 0, 1 and 2 (`0x42`-`0x45`:
    ///   26/25/23 against 18), and 8.2 in the alias ping-pong (`0x8C`/`0x8D`).
    ///   The measured jump targets were uncached; a cached target is assumed
    ///   to pay the same, the cache being mid-write, until a probe says
    ///   otherwise.
    #[inline]
    pub(crate) fn streaming_fill_wait(&mut self, phys: u32) -> u32 {
        if !self.code_stream_active {
            return 0;
        }
        let settled = self.code_fill_busy_until + u64::from(Self::STREAM_RESTART_CYCLES);
        if self.cycles >= settled {
            // Every word landed a while ago: this is ordinary cached code.
            self.code_stream_active = false;
            return 0;
        }
        if phys == self.code_stream_next {
            if phys == self.code_stream_end {
                self.code_stream_active = false;
                return 0;
            }
            let wait = self.code_stream_next_ready.saturating_sub(self.cycles) as u32;
            self.code_stream_next = phys.wrapping_add(4);
            // The bus delivers on its own clock, however fast the core eats.
            self.code_stream_next_ready += 2;
            return wait;
        }
        self.code_stream_active = false;
        (settled - self.cycles) as u32
    }

    /// [`Bus::streaming_fill_wait`] for a fetch of `phys` at clock `now`,
    /// the clock of a batch with issue cycles not yet applied: the wait, and
    /// the stream state moved on as the real call would, or `None` (nothing
    /// changed) when `now` plus the wait would reach `limit`.
    #[inline]
    pub(crate) fn streaming_fill_wait_bounded(
        &mut self,
        phys: u32,
        now: u64,
        limit: u64,
    ) -> Option<u32> {
        if !self.code_stream_active {
            return Some(0);
        }
        let settled = self.code_fill_busy_until + u64::from(Self::STREAM_RESTART_CYCLES);
        // `Some(next ready time)` when the stream goes on, `None` when it ends.
        let (wait, goes_on) = if now >= settled {
            (0, false)
        } else if phys == self.code_stream_next {
            if phys == self.code_stream_end {
                (0, false)
            } else {
                (self.code_stream_next_ready.saturating_sub(now) as u32, true)
            }
        } else {
            ((settled - now) as u32, false)
        };
        if now + u64::from(wait) + 1 >= limit {
            return None;
        }
        if goes_on {
            self.code_stream_next = phys.wrapping_add(4);
            // The bus delivers on its own clock, however fast the core eats.
            self.code_stream_next_ready += 2;
        } else {
            self.code_stream_active = false;
        }
        Some(wait)
    }

    /// Whether an instruction fetch may skip [`Bus::streaming_fill_wait`]:
    /// no code fill is streaming, the common case.
    #[inline(always)]
    pub(crate) fn code_stream_idle(&self) -> bool {
        !self.code_stream_active
    }

    /// `add_cycles(0)`, which only has effects when the slow cycle path is
    /// armed (limit oracle, GPU list walk, GPU DMA waiting on a request).
    #[inline(always)]
    pub(crate) fn add_zero_cycles(&mut self) {
        if self.limits.frozen()
            || self.experimental_gpu_list.is_some()
            || self.gpu_dma_waiting_for_request
        {
            // Inside a known quiet list window a zero advance does nothing.
            if !self.limits.frozen()
                && !self.gpu_dma_waiting_for_request
                && self.cycles <= self.gpu_quiet_until
            {
                if VERIFY_BUS_CLOCK && self.gpu_quiet_until == self.cycles {
                    self.verify_zero_advance_is_a_no_op();
                }
                return;
            }
            self.advance_cycles_slow(0);
        }
    }

    /// The instruction about to execute came out of the I-cache, as a hit
    /// or behind a fill.
    #[inline]
    pub(crate) fn note_cached_fetch(&mut self, hit: bool) {
        self.code_fetch_on_ram_bus = false;
        self.last_fetch_hit = hit;
    }

    #[inline]
    pub(crate) fn last_fetch_was_a_cache_hit(&self) -> bool {
        self.last_fetch_hit
    }

    #[inline]
    pub(crate) fn take_ram_load_from_cached_code(&mut self) -> bool {
        core::mem::take(&mut self.ram_load_from_cached_code)
    }

    /// First store into an empty write buffer reaches RAM this long after it
    /// was issued; each one behind it follows at `WRITE_QUEUE_PERIOD`.
    const WRITE_QUEUE_FIRST: u64 = 5;
    /// A write held back by a code fill reaches RAM this long after the fill
    /// lets go of the bus (fitted to hwtest v2.1 record 0x1B8).
    const WRITE_AFTER_FILL: u64 = 6;
    const WRITE_QUEUE_PERIOD: u64 = 2;

    /// Queue a CPU store in the four-entry write buffer and return the clocks
    /// the core waits for a free slot.
    ///
    /// hwtest v1.22/v1.23 on a launch PAL console, 64 stores, clocks a turn:
    /// back to back 2.0 (`0x76`), with one instruction behind each 2.0
    /// (`0x129`), with two 3.0 and with three 4.0 (`0x12A`, `0x1F`), so a store
    /// with anything behind it is one clock. Bursts of two and four stores
    /// cost one clock a store (`0x12B`, `0x12C`); a burst of eight costs twelve
    /// (`0x12D`): four slots, then one store for every write that completes.
    /// GP0 stores behave the same (`0xFA`, `0x12E`).
    #[inline]
    fn queue_store(&mut self) -> u32 {
        let now = self.cycles;
        let mut queue = self.write_queue;
        // The queue holds completion times in ascending order, then zeros
        // (every store below keeps it so), so the writes that have landed
        // are a prefix of the occupied slots. Straight-line code over the
        // four slots: the generic slice moves compile to libc calls.
        debug_assert!(queue
            .windows(2)
            .all(|w| w[1] == 0 || (w[0] != 0 && w[0] < w[1])));
        let landed = queue
            .iter()
            .filter(|&&slot| slot != 0 && slot <= now)
            .count();
        let mut len = queue.iter().filter(|&&slot| slot != 0).count();
        if landed != 0 {
            queue = shift_write_queue(queue, landed);
            len -= landed;
        }
        let mut wait = 0;
        if len == queue.len() {
            // Full: the oldest write has to land first.
            wait = queue[0] - now;
            queue = shift_write_queue(queue, 1);
            len -= 1;
        }
        let issued = now + wait;
        let newest = if len == 0 { 0 } else { queue[len - 1] };
        let mut completion =
            (issued + Self::WRITE_QUEUE_FIRST).max(newest + Self::WRITE_QUEUE_PERIOD);
        if self.code_fill_busy_until > issued {
            // The buffer cannot drain while a code fill owns the RAM bus: the
            // write starts when the fill lets go.
            completion = completion.max(self.code_fill_busy_until + Self::WRITE_AFTER_FILL);
        }
        queue[len] = completion;
        self.write_queue = queue;
        self.ram_write_buffer_ready_cycle = completion;
        wait as u32
    }

    /// Uncached instruction-fetch stall cycles.
    #[inline]
    pub(crate) fn instruction_read_stalls(&mut self, virt: u32) -> u32 {
        let on_ram = to_physical(virt) < memory::ram::MIRROR_END;
        self.code_fetch_on_ram_bus = on_ram;
        let fill_wait = if on_ram {
            self.code_fill_busy_until.saturating_sub(self.cycles) as u32
        } else {
            0
        };
        let stalls = self
            .memory_control
            .instruction_read_stalls(virt)
            .saturating_add(fill_wait);
        if on_ram {
            stalls.saturating_add(memory_timing::dram_refresh_wait(
                self.cycles,
                &mut self.dram_refresh_deadline,
                memory_timing::DRAM_REFRESH_UNCACHED_STALL_CYCLES,
            ))
        } else {
            stalls
        }
    }

    /// Start an I-cache line fill and return the stall before the missed
    /// word executes. `words` are fetched, `lead_words` of them ahead of the
    /// missed one; `streaming` is cache-control NOSTR clear, the normal state.
    /// See [`Bus::streaming_fill_wait`] for the model.
    #[inline]
    pub(crate) fn icache_fill_stalls(
        &mut self,
        phys: u32,
        words: u32,
        lead_words: u32,
        streaming: bool,
    ) -> u32 {
        if words == 0 {
            return 0;
        }
        if phys >= memory::ram::MIRROR_END {
            return self
                .memory_control
                .icache_fill_stalls(phys, words, lead_words, streaming);
        }
        // A fill cannot start until the previous one has let go, nor until
        // the stores already in the write buffer have landed: they and the
        // fill share the RAM bus, and the buffer drains first.
        let drain_wait = self.write_queue[3]
            .max(self.write_queue[2])
            .max(self.write_queue[1])
            .max(self.write_queue[0])
            .saturating_sub(self.cycles);
        let fill_wait = self
            .code_fill_busy_until
            .max(self.cycles + drain_wait)
            .saturating_sub(self.cycles) as u32;
        let refresh = memory_timing::dram_refresh_wait(
            self.cycles,
            &mut self.dram_refresh_deadline,
            memory_timing::DRAM_REFRESH_CACHED_STALL_CYCLES,
        );
        let start = self.cycles + u64::from(fill_wait + refresh);
        // One extra setup clock when a miss starts the fill mid-line.
        let mid_line = u32::from(lead_words == 0 && phys & 0xc != 0);
        let bus_cycles = words * 2 + mid_line;
        let stall = if streaming {
            let stall = 2 + mid_line + lead_words * 2;
            self.code_stream_active = true;
            self.code_stream_next = (phys & !3).wrapping_add(4);
            self.code_stream_end = (phys & !0xf)
                .wrapping_add(0x10)
                .min((phys & !3).wrapping_add((words - lead_words) * 4));
            self.code_stream_next_ready = start + u64::from(stall) + 2;
            stall
        } else {
            self.code_stream_active = false;
            bus_cycles + 1
        };
        self.code_fill_busy_until = start + u64::from(bus_cycles);
        fill_wait + refresh + stall
    }

    /// Inner cycle-advancement helper shared by `tick` and `add_cycles`.
    /// Any cycle delta must flow through this function so the timer
    /// bank's lazily evaluated counters stay consistent.
    ///
    /// Runs for every instruction, so the common case (no limit oracle,
    /// no GPU list walk, no GPU DMA waiting on a request) is kept small
    /// enough to inline; everything else goes through
    /// [`Bus::advance_cycles_slow`], which is the complete original logic.
    #[inline]
    fn advance_cycles(&mut self, n: u32) {
        if self.limits.frozen()
            || self.experimental_gpu_list.is_some()
            || self.gpu_dma_waiting_for_request
        {
            // A linked-list walk in a known quiet stretch: exactly the
            // slow path's quiet batch.
            if !self.limits.frozen()
                && !self.gpu_dma_waiting_for_request
                && self.cycles.wrapping_add(n as u64) <= self.gpu_quiet_until
            {
                self.cycles = self.cycles.wrapping_add(n as u64);
                self.gpu.decay_busy_quiet(u64::from(n));
                if let Some(list) = self.experimental_gpu_list.as_mut() {
                    // A disabled DMA channel pauses the sequencer, including
                    // its node setup delay. GPU credit still decays above.
                    if list.setup_cycles != 0 && self.dma.is_channel_enabled(2) {
                        list.setup_cycles = list.setup_cycles.saturating_sub(n);
                    }
                }
                return;
            }
            self.advance_cycles_slow(n);
            return;
        }
        self.cycles = self.cycles.wrapping_add(n as u64);
        self.gpu.decay_busy(n as u64);
    }

    #[inline(never)]
    fn advance_cycles_slow(&mut self, n: u32) {
        if self.limits.frozen() {
            // Limit oracle: the instruction runs in a free code range.
            self.limits.skip(n as u64);
            return;
        }
        if self.experimental_gpu_list.is_some() && self.limits.on(crate::limits::GPU) {
            self.finish_gpu_list_now();
        }
        // Quiet span still ahead after the last batch, when the walk loop
        // ended on one (the refresh at the end would recompute exactly it).
        let mut quiet_ahead = None;
        // Timers used to be ticked here every instruction (~25M
        // calls/sec, three accumulator-divides each). They're now
        // advanced lazily -- `service_timers()` runs once per
        // scheduler drain and on demand from MMIO read / write
        // paths. The lazy advance reads `self.cycles` so it
        // observes the same effective time the per-tick path did.
        // GPU execution credit is expressed directly in CPU/bus
        // cycles. Keeping the unit identical to the global clock makes
        // silicon-derived command costs composable with Timer 1/HBlank
        // measurements and avoids the old arbitrary 32× decay scale.
        if self.experimental_gpu_list.is_some() {
            // Interleave actual RAM fetches and FIFO consumption. Do not
            // snapshot a whole node and then pretend it arrived over time.
            let mut left = n;
            while left > 0 {
                quiet_ahead = None;
                // Host fast path: payload cycles that only queue words into a
                // FIFO that cannot run anything are applied at once.
                let run = self.gpu_list_push_run(left);
                if run > 0 {
                    left -= run;
                    continue;
                }
                // Host fast path: a run of cycles in which neither the walk
                // nor the FIFO can change anything but counters is applied
                // at once. Exactly what the per-cycle loop would do.
                let span = self.gpu_list_quiet_cycles(u32::MAX);
                let quiet = span.min(left);
                if quiet > 0 {
                    self.cycles = self.cycles.wrapping_add(u64::from(quiet));
                    self.gpu.decay_busy_quiet(u64::from(quiet));
                    if let Some(list) = self.experimental_gpu_list.as_mut() {
                        if list.setup_cycles != 0 && self.dma.is_channel_enabled(2) {
                            list.setup_cycles = list.setup_cycles.saturating_sub(quiet);
                        }
                    }
                    left -= quiet;
                    // The span is additive: what is left of it is `span`
                    // less the batch, except when it was unbounded.
                    quiet_ahead = Some(if span == u32::MAX { span } else { span - quiet });
                    continue;
                }
                self.step_gpu_list_cycle();
                left -= 1;
            }
        } else {
            self.cycles = self.cycles.wrapping_add(n as u64);
            self.gpu.decay_busy(n as u64);
        }
        if self.gpu_dma_waiting_for_request {
            quiet_ahead = None;
            // GP1 direction latches and GPU busy credit can change DREQ as
            // time advances. Retry only the waiting channel, never one whose
            // payload already ran and merely awaits its completion event.
            if self
                .scheduler
                .target(crate::scheduler::EventSlot::GpuDma)
                .is_some()
            {
                self.gpu_dma_waiting_for_request = false;
            } else {
                self.run_dma_channel(2);
            }
        }
        self.refresh_gpu_quiet_until(quiet_ahead);
    }

    /// Advance the timer bank to the current bus cycle and forward
    /// any newly-latched timer IRQs to `I_STAT`. Cheap when nothing
    /// changed (just a `last_advance` saturating-sub returning 0);
    /// the work happens only in proportion to the cycles elapsed
    /// since the last call. Read / write paths call this before
    /// observing timer state; the scheduler drain calls it once
    /// per branch-test boundary so IRQs fire on time.
    fn service_timers(&mut self) {
        self.service_timers_at(self.cycles);
    }

    fn service_timers_at(&mut self, now: u64) {
        let next_vblank = self
            .scheduler
            .target(crate::scheduler::EventSlot::VBlank)
            .unwrap_or(u64::MAX);
        let fired = self.timers.advance_to_video(
            now,
            self.hsync_cycles,
            self.gpu.dot_clock_divisor(),
            next_vblank,
            self.vblank_period,
        );
        if fired & 1 != 0 {
            self.irq.raise(IrqSource::Timer0);
        }
        if fired & 2 != 0 {
            self.irq.raise(IrqSource::Timer1);
        }
        if fired & 4 != 0 {
            self.irq.raise(IrqSource::Timer2);
        }
    }

    /// Before video timing changes (any GP1 write), bring lazily advanced
    /// timers up to the last branch boundary under the old timing, which is
    /// where the per-boundary advance would have left them, and make the
    /// next boundary advance under the new timing.
    fn settle_lazy_timers(&mut self) {
        if self.last_post_op_cycle > self.timers.last_advance_cycle() {
            self.service_timers_at(self.last_post_op_cycle);
        }
        self.timers.clear_quiet();
    }

    fn service_spu_irq(&mut self) {
        if self.spu.take_irq_pending() {
            self.irq.raise(IrqSource::Spu);
        }
    }

    fn service_gpu_irq(&mut self) {
        if self.gpu.take_irq_acknowledged() {
            self.irq.clear(IrqSource::Gpu);
        }
        if self.gpu.take_irq_requested() {
            self.irq.raise(IrqSource::Gpu);
        }
    }

    /// Switch the configured limit oracles on once the guest has completed
    /// the start poll (see `limits.rs`).
    #[cold]
    #[inline(never)]
    fn maybe_activate_limits(&mut self) {
        self.gpu_quiet_until = 0;
        let polls = self.port1_completed_polls();
        if polls < self.limits.start_poll() || self.cycles < self.limits.start_cycle() {
            return;
        }
        let mask = self.limits.activate(self.cycles);
        self.gpu.set_limit_free_draw(mask & crate::limits::GPU != 0);
        self.cdrom
            .set_limit_fast_reads(mask & crate::limits::CD != 0);
        eprintln!(
            "[limits] active at poll {polls} cycle {} oracles=[{}]",
            self.cycles,
            self.limits.describe()
        );
    }

    /// Replace the limit-oracle configuration (tests and tools; normal runs
    /// read `PSOXIDE_LIMIT_*` at construction). Activates at once when the
    /// start poll has already been reached.
    pub fn set_limit_oracles(&mut self, limits: crate::limits::LimitOracles) {
        self.gpu_quiet_until = 0;
        self.limits = limits;
        if self.limits.pending() {
            self.maybe_activate_limits();
        }
    }

    /// Free code ranges: a hardware access (I/O area or expansion ports,
    /// not RAM, scratchpad or BIOS) is charged in real time.
    #[inline]
    fn thaw_limits_for_io(&mut self, virt: u32) {
        if self.limits.frozen() {
            let phys = to_physical(virt);
            let memory = phys < memory::ram::MIRROR_END
                || (memory::scratchpad::BASE
                    ..memory::scratchpad::BASE + memory::scratchpad::SIZE as u32)
                    .contains(&phys)
                || (memory::bios::BASE..memory::bios::BASE + memory::bios::SIZE as u32)
                    .contains(&phys);
            if !memory {
                self.limits.thaw();
            }
        }
    }

    /// Whether limit oracle `bit` (a `limits::*` constant) is on.
    #[inline]
    pub fn limit(&self, bit: u32) -> bool {
        self.limits.on(bit)
    }

    /// GPU oracle: walk an in-flight linked list to its end now. The walk
    /// only stops early if the channel is disabled or the GPU refuses a
    /// node, which a drawing-free GPU does not do.
    fn finish_gpu_list_now(&mut self) {
        self.gpu_quiet_until = 0;
        let mut guard = 0u32;
        while self.experimental_gpu_list.is_some() && guard < 0x0400_0000 {
            if let Some(list) = self.experimental_gpu_list.as_mut() {
                list.setup_cycles = 0;
            }
            let before = self
                .experimental_gpu_list
                .as_ref()
                .map(|list| (list.address, list.word, list.remaining, list.need_header));
            self.advance_experimental_gpu_list();
            self.gpu.decay_busy(0);
            let after = self
                .experimental_gpu_list
                .as_ref()
                .map(|list| (list.address, list.word, list.remaining, list.need_header));
            if before == after {
                break;
            }
            guard += 1;
        }
    }

    /// Cumulative cycles since reset.
    pub fn cycles(&self) -> u64 {
        self.cycles
    }

    /// Raw view of the 2 MiB main RAM. For headless `--dump-ram`
    /// snapshots and offline diffing.
    pub fn ram(&self) -> &[u8] {
        &self.ram[..]
    }

    /// Serve the dev kit PC link from `root`: `BREAK 0x101..0x107` then
    /// reads and writes host files instead of raising an exception.
    pub fn enable_pcdrv(&mut self, root: std::path::PathBuf) {
        self.pcdrv = Some(Box::new(crate::pcdrv::PcDrv::new(root)));
    }

    pub(crate) fn pcdrv_enabled(&self) -> bool {
        self.pcdrv.is_some()
    }

    /// Answer a PC link `BREAK` if the device is on and `code` is one of
    /// its calls. Returns `(v0, v1)`, or `None` to take the exception.
    pub(crate) fn pcdrv_call(&mut self, code: u32, args: [u32; 3]) -> Option<(u32, u32)> {
        if !(crate::pcdrv::FIRST_CODE..=crate::pcdrv::LAST_CODE).contains(&code) {
            return None;
        }
        let drv = self.pcdrv.as_mut()?;
        let result = drv.call(code, args, &mut self.ram[..]);
        // A read lands in RAM behind the CPU's back, like a DMA: let the
        // page write counters (cache invalidation) see the buffer.
        if code == 0x105 && result.0 == 0 {
            let ram_len = self.ram.len();
            let start = (args[2] & 0x1fff_ffff) as usize % ram_len;
            let len = (result.1 as usize).min(ram_len - start);
            self.ram_pages.touch_range(start, len);
        }
        Some(result)
    }

    /// Record `addr` as seen on an unmapped *read*, returning
    /// `true` the first time so the caller logs once.
    fn log_unmapped_read_once(&mut self, addr: u32) -> bool {
        self.unmapped_read_seen.insert(addr)
    }

    /// Record `addr` as seen on an unmapped *write*, returning
    /// `true` the first time so the caller logs once.
    fn log_unmapped_write_once(&mut self, addr: u32) -> bool {
        self.unmapped_write_seen.insert(addr)
    }

    /// Drive the VBlank + DMA + (eventually) CDROM / SPU event
    /// loops once. Provided as a public entry point so tests can
    /// advance peripheral state directly without stepping the CPU.
    /// Production callers hit it transitively via
    /// [`Bus::tick`] → [`Bus::drain_scheduler_events`].
    pub fn run_vblank_scheduler(&mut self) {
        self.drain_scheduler_events();
    }

    /// Pump the SPU forward by `n` samples on exact 768-cycle edges.
    ///
    /// This advances the deadline even beyond the current bus cycle. It is a
    /// low-level synthesis/test primitive; CPU-running callers must instead use
    /// [`Bus::run_spu_to_current_cycle`] to avoid synthesizing elapsed audio twice.
    ///
    /// Also forwards any CD audio samples the CDROM has decoded
    /// (CD-DA / XA ADPCM) into the SPU's CD input mix -- one
    /// drain-and-feed per call keeps the latency bounded.
    pub fn run_spu_samples(&mut self, n: usize) {
        self.cdrom.pump_cdda_samples(n);
        // Move any freshly-decoded CDROM audio into the SPU's CD
        // input queue so it participates in this frame's mix.
        if self.cdrom.cd_audio_queue_len() != 0 {
            let cd_samples = self.cdrom.drain_cd_audio();
            self.spu.feed_cd_audio(&cd_samples);
        }
        for _ in 0..n {
            let sample_cycle = self.spu_sample_deadline;
            self.spu_sample_deadline = self
                .spu_sample_deadline
                .saturating_add(crate::spu::SAMPLE_CYCLES);
            self.spu.tick_sample(sample_cycle);
            self.service_spu_irq();
        }
    }

    /// Produce every SPU sample whose exact clock edge has elapsed. The phase
    /// belongs to the emulated machine, so BIOS warmup and frontend handoffs
    /// cannot discard a partial sample period. The return value counts newly
    /// produced samples, not samples already queued: consumers must drain based
    /// on the SPU output queue, even when this call returns zero.
    pub fn run_spu_to_current_cycle(&mut self) -> usize {
        if self.spu_sample_deadline > self.cycles {
            return 0;
        }
        let elapsed = self.cycles - self.spu_sample_deadline;
        let due = (elapsed / crate::spu::SAMPLE_CYCLES + 1) as usize;
        self.run_spu_samples(due);
        due
    }

    /// Borrow the interrupt controller -- caller can `.raise()` sources
    /// or inspect state without going through MMIO.
    pub fn irq_mut(&mut self) -> &mut Irq {
        &mut self.irq
    }

    /// Diagnostic: per-channel count of CHCR writes with the start
    /// bit set since reset. Index 0..=6 corresponds to MDEC-in,
    /// MDEC-out, GPU, CD-ROM, SPU, PIO, OTC.
    pub fn dma_start_triggers(&self) -> [u64; 7] {
        self.dma.start_trigger_counts
    }

    /// Per-channel cycles each DMA channel has spent with a transfer in
    /// flight (start to completion), including the running part of a
    /// transfer still in progress. Diagnostic only.
    pub fn dma_busy_cycles(&self) -> [u64; 7] {
        std::array::from_fn(|ch| {
            let running =
                self.dma_active_since[ch].map_or(0, |start| self.cycles.saturating_sub(start));
            self.dma_busy_cycles[ch].saturating_add(running)
        })
    }

    /// True when some source is both pending in `I_STAT` and enabled
    /// in `I_MASK`. The CPU mirrors this into `COP0.CAUSE.IP[2]`.
    pub fn external_interrupt_pending(&mut self) -> bool {
        self.run_spu_to_current_cycle();
        self.irq.pending_tick()
    }

    /// Borrow the IRQ controller immutably for diagnostics.
    pub fn irq(&self) -> &Irq {
        &self.irq
    }

    /// Borrow the timer bank immutably for diagnostics.
    pub fn timers(&self) -> &Timers {
        &self.timers
    }

    /// Copy a PSX-EXE payload into RAM at its declared load address.
    ///
    /// The caller is expected to also seed the CPU (see
    /// [`crate::Cpu::seed_from_exe`]) so execution begins at the
    /// EXE's entry point.
    ///
    /// The header comes from the disc or file being booted, so it is
    /// untrusted: a range running past the end of RAM wraps through the
    /// 2 MiB RAM mirror, as CPU stores to those addresses do, instead of
    /// panicking. A well-formed EXE never reaches the wrap.
    ///
    /// Used by `PSOXIDE_EXE` side-loading in the frontend / smoke
    /// harness to bypass the BIOS entirely and run homebrew directly.
    pub fn load_exe_payload(&mut self, load_addr: u32, payload: &[u8]) {
        let ram_len = self.ram.len();
        // Only the last RAM-sized window of an oversized payload survives
        // the wrap, exactly as sequential stores would leave it.
        let skip = payload.len().saturating_sub(ram_len);
        let mut at = (load_addr as usize).wrapping_add(skip) % ram_len;
        let mut rest = &payload[skip..];
        while !rest.is_empty() {
            let n = rest.len().min(ram_len - at);
            self.ram[at..at + n].copy_from_slice(&rest[..n]);
            self.ram_pages.touch_range(at, n);
            rest = &rest[n..];
            at = 0;
        }
    }

    /// Zero the optional BSS range declared by a PSX-EXE header.
    ///
    /// The BIOS clears this area before jumping to the executable;
    /// side-load and fast-boot paths need to do the same because they
    /// bypass the BIOS loader. Like [`Bus::load_exe_payload`], an
    /// untrusted range wraps through the RAM mirror rather than panicking.
    pub fn clear_exe_bss(&mut self, bss_addr: u32, bss_size: u32) {
        let ram_len = self.ram.len();
        let mut left = (bss_size as usize).min(ram_len);
        let mut at = bss_addr as usize % ram_len;
        while left > 0 {
            let n = left.min(ram_len - at);
            self.ram[at..at + n].fill(0);
            self.ram_pages.touch_range(at, n);
            left -= n;
            at = 0;
        }
    }

    /// Zero an address range in main RAM after KSEG/KUSEG address
    /// normalization. The end address is exclusive.
    pub fn clear_ram_range(&mut self, start_addr: u32, end_addr: u32) {
        let start = (start_addr & crate::ram::MASK) as usize;
        let end = (end_addr & crate::ram::MASK) as usize;
        if end <= start {
            return;
        }
        // Both ends are masked into the 2 MiB window, so `end` is in range.
        self.ram[start..end].fill(0);
        self.ram_pages.touch_range(start, end - start);
    }

    /// Run DMA on a single channel after its CHCR was just written
    /// with the start bit set. Each CHCR write goes to exactly one
    /// channel's handler, NOT a sweep across every channel. That
    /// distinction matters: if another channel's transfer was still
    /// in-flight (start bit set, awaiting its scheduled completion), a
    /// sweep re-runs it and schedules a second target that overwrites
    /// the first.
    /// Channels named by `PSOXIDE_WEDGE_DMA` (a bitmask, decimal or
    /// `0x`-prefixed) latch busy forever instead of transferring, the way
    /// a real controller does when a kick never completes.
    ///
    /// Modelling ideal hardware is what let three separate guest hangs
    /// reach burned discs: the emulator's DMA always completes, so a
    /// `while is_busy {}` that hangs a console runs clean here. With this
    /// set, a headless run reproduces the wedge instead.
    fn dma_wedge_mask() -> u8 {
        static MASK: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
        *MASK.get_or_init(|| {
            let Ok(raw) = std::env::var("PSOXIDE_WEDGE_DMA") else {
                return 0;
            };
            let raw = raw.trim();
            let parsed = match raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
                Some(hex) => u8::from_str_radix(hex, 16),
                None => raw.parse::<u8>(),
            };
            parsed.unwrap_or(0)
        })
    }

    fn run_dma_channel(&mut self, ch: usize) {
        self.gpu_quiet_until = 0;
        if Self::dma_wedge_mask() & (1 << ch) != 0 {
            // No transfer, no scheduled completion: CHCR keeps its START
            // bit, so `is_busy` stays true and any later kick on this
            // channel is ignored, exactly like the silicon failure.
            return;
        }
        // Each channel: run the transfer now (so memory / GPU state is
        // up-to-date for any immediate follow-up reads), but defer the
        // CHCR start-bit clear and DMA IRQ raise to the channel's
        // scheduled completion cycle, one cycle per word transferred
        // unless a channel's own model says otherwise. Software polling
        // CHCR must see the start bit set for that window; an immediate
        // IRQ raise reaches the handler about an hblank early and shifts
        // the game's instruction trace (gate-pinned).
        use crate::scheduler::EventSlot;
        if ch <= 1 && crate::env_flag!("PSOXIDE_TRACE_MDEC_DMA") {
            let channel = self.dma.channels[ch];
            eprintln!(
                "[mdec-dma] start ch={ch} cycle={} dpcr={:#010x} bcr={:#010x} chcr={:#010x} out_ready={}",
                self.cycles,
                self.dma.dpcr,
                channel.block_control,
                channel.channel_control,
                self.mdec.can_dma_out()
            );
        }
        if matches!(ch, 0..=4 | 6) && self.dma_active_since[ch].is_none() {
            self.dma_active_since[ch] = Some(self.cycles);
        }
        // Run only the channel whose CHCR was just written.
        match ch {
            0 => self.start_mdec_in_dma(),
            1 => {
                self.try_schedule_ready_mdec_out();
            }
            2 => {
                if let Some(gpu_cycles) = self.run_dma_gpu() {
                    let gpu_cycles = if self.limits.on(crate::limits::GPU) {
                        1
                    } else {
                        gpu_cycles
                    };
                    let target = self.cycles + gpu_cycles as u64;
                    self.log_dma_schedule("GpuDma", gpu_cycles as u64, target);
                    self.scheduler
                        .schedule(EventSlot::GpuDma, self.cycles, gpu_cycles as u64);
                    // Only the words that move compete for main RAM: the part
                    // of a paced block spent waiting on the GPU is not.
                    let waited =
                        u64::from(std::mem::take(&mut self.gpu_dma_wait)).min(gpu_cycles as u64);
                    self.begin_dma_block_run(2, gpu_cycles as u64);
                    if waited > 0 {
                        if let Some(run) = self.dma_block_runs[0].as_mut() {
                            run.start += waited;
                        }
                    }
                }
            }
            3 => {
                let ch = self.dma.channels[3];
                let fifo_len = self.cdrom.data_fifo_len();
                let armed = self.cdrom.data_transfer_armed();
                if let Some(cdrom_words) = self.run_dma_cdrom() {
                    // Built only for the opt-in DMA log: formatting it on
                    // every CD transfer allocated in ordinary play.
                    let label = if self.dma_log_enabled {
                        format!(
                        "CdrDma words={cdrom_words} fifo={fifo_len} armed={} madr=0x{:08x} bcr=0x{:08x} chcr=0x{:08x}",
                        armed as u8, ch.base, ch.block_control, ch.channel_control
                    )
                    } else {
                        String::new()
                    };
                    if cdrom_words == 0 {
                        self.log_dma_schedule(&label, 0, self.cycles);
                        if self.complete_dma_channel(3) {
                            self.irq.raise(IrqSource::Dma);
                        }
                    } else if self.dma.channels[3].channel_control == 0x1140_0100 {
                        // Chopped bursts leave the CPU its windows.
                        let delay = (cdrom_words / 4).max(1) as u64;
                        let target = self.cycles + delay;
                        self.log_dma_schedule(&label, delay, target);
                        self.scheduler
                            .schedule(EventSlot::CdDma, self.cycles, delay);
                    } else {
                        // The drive's data port is slow and the transfer owns
                        // the bus: the CPU, loads and stores alike, waits for
                        // the whole burst, and CHCR reads idle after it.
                        let hold = Self::cd_dma_clocks(cdrom_words);
                        self.log_dma_schedule(&label, hold, self.cycles + hold);
                        self.add_cycles(hold as u32);
                        if self.complete_dma_channel(3) {
                            self.irq.raise(IrqSource::Dma);
                        }
                    }
                }
            }
            4 => {
                if let Some(spu_delay) = self.run_dma_spu() {
                    let target = self.cycles + spu_delay as u64;
                    self.log_dma_schedule("SpuDma", spu_delay as u64, target);
                    self.scheduler
                        .schedule(EventSlot::SpuDma, self.cycles, spu_delay as u64);
                    self.begin_dma_block_run(4, spu_delay as u64);
                }
            }
            6 => {
                let otc_words = if self.dma.is_channel_enabled(6) {
                    self.ram_pages.touch_all();
                    self.dma.run_otc(&mut self.ram[..])
                } else {
                    0
                };
                if otc_words > 0 {
                    // OTC owns the main-RAM bus for the complete transfer, so
                    // the CPU cannot execute the following CHCR read until the
                    // ordering table is finished. PS1 DRAM hyper-page mode is
                    // one cycle per word plus one row-address setup per 16
                    // words, which reproduces the console's OTC clear time in
                    // the timed OTC hardware-test records.
                    let otc_cycles = if self.limits.on(crate::limits::GPU) {
                        0
                    } else {
                        otc_words.saturating_add(otc_words.div_ceil(16))
                    };
                    // SCPH-9902 PX6 capture: the first CHCR read after the
                    // CPU regains the bus still sees START|TRIGGER, and the
                    // immediately following read sees both clear. Keep the
                    // completion edge one cycle beyond the bus-hold window;
                    // the first MMIO read starts in that observable slot and
                    // advances through the scheduled clear for the next read.
                    let completion_delay = otc_cycles.saturating_add(2);
                    let target = self.cycles + completion_delay as u64;
                    self.log_dma_schedule("GpuOtc", completion_delay as u64, target);
                    self.scheduler.schedule(
                        EventSlot::OtcDma,
                        self.cycles,
                        completion_delay as u64,
                    );
                    self.add_cycles(otc_cycles);
                }
            }
            _ => {
                // Channel 5 (PIO) + invalid indices -- skip silently: no
                // PS1 peripheral uses the expansion-port DMA channel.
            }
        }
    }

    /// Optional per-DMA-schedule log. Off by default; the
    /// `probe_dma_schedules` example enables it via the setter to
    /// capture every DMA completion's `(cycle_now, delta, target)`
    /// for cycle-parity diagnosis. Stored on the bus so the probe
    /// can drain it after a run without poking CPU-execution paths.
    pub fn set_dma_log_enabled(&mut self, enabled: bool) {
        self.dma_log_enabled = enabled;
        if enabled {
            self.dma_log.clear();
        }
    }

    /// Drain collected DMA schedule events.
    pub fn drain_dma_log(&mut self) -> Vec<(String, u64, u64, u64)> {
        std::mem::take(&mut self.dma_log)
    }

    /// Enable or disable capture of `(transfer, node_address, header)` for
    /// every ordering-table node consumed by linked-list GPU DMA.
    pub fn set_gpu_linked_list_log_enabled(&mut self, enabled: bool) {
        self.gpu_linked_list_log_enabled = enabled;
        if enabled {
            self.gpu_linked_list_transfer = 0;
            self.gpu_linked_list_log.clear();
        }
    }

    /// Return the captured linked-list GPU DMA nodes.
    pub fn gpu_linked_list_log(&self) -> &[(u32, u32, u32)] {
        &self.gpu_linked_list_log
    }

    fn log_dma_schedule(&mut self, kind: &str, delta: u64, target: u64) {
        if self.dma_log_enabled {
            self.dma_log
                .push((kind.to_string(), self.cycles, delta, target));
        }
    }

    /// Start a kicked DMA0 transfer into the MDEC, or park it until the
    /// MDEC raises its data-in request (status bit 28). Silicon moves no
    /// word without the request: a kick behind a lost enable waits forever
    /// (hardware tests v1.26, sequence E: CHCR busy, 0 words moved).
    fn start_mdec_in_dma(&mut self) {
        use crate::scheduler::EventSlot;
        if self.dma.channels[0].channel_control & (1 << 24) != 0 {
            self.mdec.note_dma_in_kick();
        }
        if self.dma.is_channel_enabled(0)
            && self.dma.channels[0].channel_control & (1 << 24) != 0
            && !self.mdec.dma_in_request()
        {
            if crate::env_flag!("PSOXIDE_TRACE_MDEC_DMA") {
                eprintln!(
                    "[mdec-dma] input waits for the data-in request cycle={}",
                    self.cycles
                );
            }
            self.mdec.set_dma_in_waiting(true);
            return;
        }
        self.mdec.set_dma_in_waiting(false);
        if let Some(mdec_words) = self.run_dma_mdec_in() {
            if crate::env_flag!("PSOXIDE_TRACE_MDEC_DMA") {
                eprintln!(
                    "[mdec-dma] input accepted cycle={} words={mdec_words} command={:#010x} state={:?} rle={} next={:?} out_ready={} wait_for_out={}",
                    self.cycles,
                    self.mdec.command_history().last().copied().unwrap_or(0),
                    self.mdec.state(),
                    self.mdec.queued_rle_halfwords(),
                    self.mdec.next_rle_halfword(),
                    self.mdec.output_ready(),
                    self.mdec.decode_dma0_waits_for_output()
                );
            }
            if self.mdec.decode_dma0_waits_for_output() {
                self.try_schedule_ready_mdec_out();
            } else {
                let target = self.cycles + mdec_words as u64;
                self.log_dma_schedule("MdecIn", mdec_words as u64, target);
                self.scheduler
                    .schedule(EventSlot::MdecInDma, self.cycles, mdec_words as u64);
            }
        }
    }

    /// Re-check a DMA0 kick parked on the MDEC's data-in request after an
    /// MDEC register write: an enable or a command can raise the request.
    fn service_mdec_dma_request(&mut self) {
        if !self.mdec.dma_in_waiting() {
            return;
        }
        if self.dma.channels[0].channel_control & (1 << 24) == 0 {
            self.mdec.set_dma_in_waiting(false);
            return;
        }
        // A request raised while DPCR pauses DMA0 must keep its parked
        // kick. The start helper cannot transfer while the channel is off.
        if self.mdec.dma_in_request() && self.dma.is_channel_enabled(0) {
            self.start_mdec_in_dma();
        }
    }

    fn try_schedule_ready_mdec_out(&mut self) {
        use crate::scheduler::EventSlot;

        if self.scheduler.is_pending(EventSlot::MdecOutDma) || !self.mdec.can_dma_out() {
            if crate::env_flag!("PSOXIDE_TRACE_MDEC_DMA") {
                eprintln!(
                    "[mdec-dma] output deferred cycle={} pending={} can_out={}",
                    self.cycles,
                    self.scheduler.is_pending(EventSlot::MdecOutDma),
                    self.mdec.can_dma_out()
                );
            }
            return;
        }
        if let Some(mdec_words) = self.run_dma_mdec_out() {
            // Output DMA completes after a fixed cycle count per 32-bit word.
            let delay = mdec_words as u64 * MDEC_OUT_CYCLES_PER_WORD;
            let target = self.cycles + delay;
            self.log_dma_schedule("MdecOut", delay, target);
            self.scheduler
                .schedule(EventSlot::MdecOutDma, self.cycles, delay);
            if crate::env_flag!("PSOXIDE_TRACE_MDEC_DMA") {
                eprintln!(
                    "[mdec-dma] output scheduled cycle={} words={mdec_words} delay={delay}",
                    self.cycles
                );
            }
        } else if crate::env_flag!("PSOXIDE_TRACE_MDEC_DMA") {
            let channel = self.dma.channels[1];
            eprintln!(
                "[mdec-dma] output not armed cycle={} dpcr={:#010x} bcr={:#010x} chcr={:#010x}",
                self.cycles, self.dma.dpcr, channel.block_control, channel.channel_control
            );
        }
    }

    /// Execute DMA channel 0 → MDEC input. Ships command + RLE data
    /// from main RAM to the MDEC's input queue. Sync mode 1 (block)
    /// is the only mode PS1 software uses for this channel.
    fn run_dma_mdec_in(&mut self) -> Option<u32> {
        if !self.dma.is_channel_enabled(0) {
            return None;
        }
        let ch = &self.dma.channels[0];
        if (ch.channel_control >> 24) & 1 == 0 {
            return None;
        }
        let total_words = mdec_dma_word_count(ch.block_control, ch.channel_control);
        let descending = (ch.channel_control >> 1) & 1 != 0;
        let start = ch.base & (crate::ram::MASK & !3);
        let end = u64::from(start) + u64::from(total_words) * 4;
        if !descending && end <= self.ram.len() as u64 {
            // The usual transfer: an ascending run inside RAM, handed over in place.
            self.mdec
                .dma_write_in_bytes(&self.ram[start as usize..end as usize]);
            // MADR ends where the last word went (hwtest v2.1 record 0x798).
            self.dma.channels[0].base = end as u32 & 0x00ff_ffff;
            return Some(total_words);
        }
        let step: u32 = if descending { 0xffff_fffcu32 } else { 4 };
        let mut addr = start;
        let mut words: Vec<u32> = Vec::with_capacity(total_words as usize);
        for _ in 0..total_words {
            words.push(read_ram_u32(&self.ram[..], addr));
            addr = addr.wrapping_add(step);
        }
        self.mdec.dma_write_in(&words);
        // MADR ends where the last word went (hwtest v2.1 record 0x798).
        self.dma.channels[0].base = addr & 0x00ff_ffff;
        Some(total_words)
    }

    /// Execute DMA channel 1 → main RAM from MDEC output. Pulls
    /// decoded pixel words from the MDEC's output queue and writes
    /// them to main RAM at `MADR`.
    fn run_dma_mdec_out(&mut self) -> Option<u32> {
        if !self.dma.is_channel_enabled(1) {
            return None;
        }
        if !self.mdec.can_dma_out() {
            return None;
        }
        let ch = &self.dma.channels[1];
        if (ch.channel_control >> 24) & 1 == 0 {
            return None;
        }
        let total_words = mdec_dma_word_count(ch.block_control, ch.channel_control);
        let descending = (ch.channel_control >> 1) & 1 != 0;
        let start = ch.base & (crate::ram::MASK & !3);
        if !descending {
            // The usual transfer: ascending, so the words land in RAM as one
            // run (two when it wraps past the end of RAM).
            let mut addr = start;
            let mut left = total_words as usize;
            while left > 0 {
                let offset = (addr & crate::ram::MASK) as usize;
                let words = left.min((self.ram.len() - offset) / 4);
                let bytes = words * 4;
                self.mdec
                    .dma_read_out_bytes(&mut self.ram[offset..offset + bytes]);
                self.ram_pages.touch_range(offset, bytes);
                addr = addr.wrapping_add(bytes as u32);
                left -= words;
            }
            // MADR ends where the last word went (hwtest v2.1 record 0x798).
            self.dma.channels[1].base = addr & 0x00ff_ffff;
            return Some(total_words);
        }
        let mut addr = start;
        let mut words = vec![0u32; total_words as usize];
        self.mdec.dma_read_out(&mut words);
        for word in words {
            let offset = (addr & crate::ram::MASK) as usize;
            if offset + 4 <= self.ram.len() {
                self.ram[offset..offset + 4].copy_from_slice(&word.to_le_bytes());
                self.ram_pages.touch(offset);
            }
            addr = addr.wrapping_add(0xffff_fffc);
        }
        // MADR ends where the last word went (hwtest v2.1 record 0x798).
        self.dma.channels[1].base = addr & 0x00ff_ffff;
        Some(total_words)
    }

    /// Execute DMA channel 4 ↔ SPU. The SPU FIFO cadence follows the active
    /// memory-controller profile: 16 CPU cycles per halfword on the earlier
    /// public COMMON0=5 profile and 32 on the captured late PAL profile.
    ///
    /// - Direction bit 0 = 1: main RAM → SPU RAM (normal -- upload sample data).
    /// - Direction bit 0 = 0: SPU RAM → main RAM (rare -- live capture).
    ///
    /// CHCR start/busy bits are NOT cleared here; the completion
    /// handler in `drain_scheduler_events` does that at the scheduled
    /// cycle.
    fn run_dma_spu(&mut self) -> Option<u32> {
        self.run_spu_to_current_cycle();
        if !self.dma.is_channel_enabled(4) {
            return None;
        }
        let ch = &self.dma.channels[4];
        if (ch.channel_control >> 24) & 1 == 0 {
            return None;
        }
        // SPUCNT must be in a DMA transfer mode (write or read) for
        // the transfer to land; otherwise the channel is armed but
        // the SPU doesn't accept words. Games always program SPUCNT
        // before kicking the channel, so this is a belt-and-braces
        // check.
        if !self.spu.dma_transfer_enabled() {
            // Still return Some so the completion IRQ fires -- the
            // CHCR start bit must clear or the BIOS's DMA-wait loop
            // hangs forever.
            return Some(0);
        }
        self.spu.begin_dma(self.cycles);
        let sync_mode = (ch.channel_control >> 9) & 0x3;
        let bcr = ch.block_control;
        // BCR length is a count of 32-bit DMA words. Each transferred word
        // maps to TWO 16-bit SPU-RAM halfwords, so the SPU receives twice
        // this many halfwords.
        // Completion timing is governed by the SPU FIFO engine, not merely
        // the much faster main-RAM DMA bus transaction.
        let (word_count, block_words): (u32, u32) = match sync_mode {
            0 => {
                let words = bcr & 0xffff;
                (words, words)
            }
            1 => {
                let block_size = bcr & 0xffff;
                // A block count of 0 is 65,536 blocks, not none (hwtest v2.1).
                let block_count = match (bcr >> 16) & 0xffff {
                    0 => 0x1_0000,
                    count => count,
                };
                (
                    block_size
                        .saturating_mul(block_count)
                        .min(DMA_RUNAWAY_WORD_CAP),
                    block_size,
                )
            }
            _ => (0, 0), // Linked list + reserved -- not used for SPU.
        };
        let halfword_count = word_count.saturating_mul(2);
        let to_spu = ch.channel_control & 1 != 0;
        let step: u32 = if (ch.channel_control >> 1) & 1 != 0 {
            0xffff_fffeu32
        } else {
            2
        };
        let mut addr = ch.base & crate::ram::MASK;
        if to_spu {
            let mut words: Vec<u16> = Vec::with_capacity(halfword_count as usize);
            for _ in 0..halfword_count {
                words.push(read_ram_u16(&self.ram[..], addr));
                addr = addr.wrapping_add(step);
            }
            if !self.scph_9902_spu_dma_aperture || self.spu.dma_write_ready_at(self.cycles) {
                self.spu.dma_write(&words);
            } else {
                // SCPH-9902 accepts the first 32-bit DMA word while the
                // freshly-written SPUCNT mode is still crossing into the
                // sample-clock domain, then stops accepting the burst.
                // Preserve that single-word aperture instead of treating
                // an early kick as either a full transfer or a total drop.
                self.spu.dma_write(&words[..words.len().min(2)]);
            }
        } else {
            let mut words = vec![0u16; halfword_count as usize];
            self.spu.dma_read_blocks(
                &mut words,
                block_words.saturating_mul(2) as usize,
                self.memory_control.spu_dma_read_is_stable(),
            );
            for word in words {
                write_ram_u16(&mut self.ram[..], addr, word);
                self.ram_pages.touch((addr & crate::ram::MASK) as usize);
                addr = addr.wrapping_add(step);
            }
        }
        self.service_spu_irq();
        Some(self.memory_control.spu_dma_cycles(word_count))
    }

    /// Execute DMA channel 3 → CPU. Block mode (sync=1) is the only
    /// mode used for CD-ROM reads: pull `BS × BA` words from the data
    /// FIFO and write them to RAM at `MADR` with +4 step. Returns
    /// `Some(word_count)` when a transfer was kicked (so the caller
    /// can schedule the completion IRQ), `None` when the channel
    /// wasn't armed. CHCR start/busy bits are NOT cleared here -- the
    /// per-channel scheduler does that at the completion cycle.
    fn run_dma_cdrom(&mut self) -> Option<u32> {
        if !self.dma.is_channel_enabled(3) {
            return None;
        }
        let ch = self.dma.channels[3];
        if (ch.channel_control >> 24) & 1 == 0 {
            return None;
        }
        // A DMA3 kick is rejected only until a sector is ready in the
        // transfer buffer. It does not require the request-register bit
        // that gates MMIO data reads: one commercial CDROM handler kicks
        // DMA before that latch is armed and expects CHCR bit 24 to remain
        // busy for the scheduled DMA window.
        if self.cdrom.data_fifo_len() == 0 {
            return Some(0);
        }
        let sync_mode = (ch.channel_control >> 9) & 0x3;
        // PSX BIOS + most games use sync mode 1 (block request) for
        // CDROM reads, but some firmware paths use sync mode 0
        // (manual / immediate). They differ only in how BCR is
        // interpreted:
        //
        //   mode 0 (manual): BCR is the total number of words to
        //                    transfer. BA is ignored.
        //   mode 1 (block):  BCR is (BA << 16) | BS -- transfer BS
        //                    words per request, BA times.
        //
        // Both result in the same byte flow from the CDROM data
        // FIFO to RAM; computing `total_words` from the right BCR
        // encoding is what matters. Earlier we short-circuited
        // sync_mode!=1 to Some(0), which silently dropped every
        // BIOS disc read: the FIFO still filled (we saw LBA 16 in
        // it from cdrom_drive_test) but its bytes never landed in
        // RAM, and the BIOS's PVD parse fell back to reading
        // LBA 0 on empty input.
        let bcr = ch.block_control;
        let requested_words = match sync_mode {
            0 => bcr & 0xffff,
            1 => {
                let block_size = bcr & 0xffff;
                let block_count = (bcr >> 16) & 0xffff;
                block_size * block_count.max(1)
            }
            _ => {
                // Linked-list (2) + reserved (3) -- not used for
                // CDROM. Drop the trigger silently.
                return Some(0);
            }
        };
        // A BCR asking for zero words falls back to the active sector size
        // (Ape Escape programs `0001/0000` and expects a full 2048-byte
        // transfer). The FIFO already holds the exact transfer payload, so
        // derive the word count from its live length.
        let total_words = if requested_words == 0 {
            self.cdrom.data_fifo_words()
        } else {
            requested_words
        };
        let mut addr = ch.base & (crate::ram::MASK & !3);
        let step: u32 = if (ch.channel_control >> 1) & 1 != 0 {
            0xffff_fffcu32
        } else {
            4
        };

        for _ in 0..total_words {
            let b0 = self.cdrom.pop_dma_data_byte() as u32;
            let b1 = self.cdrom.pop_dma_data_byte() as u32;
            let b2 = self.cdrom.pop_dma_data_byte() as u32;
            let b3 = self.cdrom.pop_dma_data_byte() as u32;
            let word = b0 | (b1 << 8) | (b2 << 16) | (b3 << 24);
            let offset = (addr & crate::ram::MASK) as usize;
            if offset + 4 <= self.ram.len() {
                self.ram[offset..offset + 4].copy_from_slice(&word.to_le_bytes());
                self.ram_pages.touch(offset);
            }
            addr = addr.wrapping_add(step);
        }
        Some(total_words)
    }

    /// Execute DMA channel 2 → GPU (GP0). Supports all three useful sync
    /// modes:
    ///
    /// - **Mode 0 (manual)**: Ship the low BCR halfword's word count. GPU
    ///   transfers begin from CHCR's busy bit alone; unlike OTC, channel 2
    ///   does not require the separate manual-trigger bit.
    /// - **Mode 1 (block)**: Ship `BS × BA` words starting at
    ///   `MADR` straight into GP0, with the `MADR` step direction
    ///   given by CHCR bit 1 (+4 or -4). PS1 always uses +4 direction
    ///   for CPU→GPU.
    /// - **Mode 2 (linked list)**: Walk a chain of packets in RAM.
    ///   Each node header is `[NN AAAAAA]` -- top byte = word count
    ///   (following 32-bit words to ship to GP0), low 24 bits = next
    ///   node address. Terminator is `AAAAAA == 0xFFFFFF`.
    ///
    /// Returns `Some(completion_cycles)` when a transfer was kicked
    /// (caller uses it to schedule the GpuDma event), `None` when
    /// the channel wasn't armed. CHCR start/busy bits are NOT cleared
    /// here -- the scheduler does that at the completion cycle.
    ///
    /// `completion_cycles` depends on sync mode, transfer direction, and
    /// whether GP0 is currently receiving an A0h VRAM upload:
    ///
    /// - **A0h image upload**: calibrated against JaCzekanski/ps1-tests
    ///   build-158 `dma/chopping/psx.log`. Real hardware costs roughly one
    ///   cycle per word plus ten cycles per mode-1 block. Manual chopping
    ///   adds the programmed CPU window plus six arbitration cycles per DMA
    ///   window.
    /// - **Block command traffic**: follows the captured NOP-DMA sweep: DRAM
    ///   hyper-page transfer (17 clocks per 16 words), ten request-arbitration
    ///   clocks per block, and five fixed setup clocks.
    /// - **GPU→RAM download**: about 2.195 cycles per packed 32-bit word,
    ///   calibrated against the public 320×240 `gpu/bandwidth` silicon run.
    /// - **Linked list**: one cycle per word traversed, headers included
    ///   (gate-pinned; the console's list-walk cost is only measured for
    ///   the cases in the list-busy hardware tests).
    fn run_dma_gpu(&mut self) -> Option<u32> {
        let ch = &self.dma.channels[2];
        if (ch.channel_control >> 24) & 1 == 0 {
            self.gpu_dma_waiting_for_request = false;
            return None;
        }
        if !self.dma.is_channel_enabled(2) {
            // DPCR suspends an armed request; re-enabling it must not lose
            // the pending CHCR. This also recovers that state after restore.
            self.gpu_dma_waiting_for_request = true;
            return None;
        }
        let sync_mode = (ch.channel_control >> 9) & 0x3;
        let direction_to_device = ch.channel_control & 1 != 0;
        // Request and linked-list modes are gated by the GPU's DREQ output.
        // Manual mode is CPU-triggered and does not require DREQ. Crucially,
        // check before fetching either a linked-list header or payload RAM.
        if matches!(sync_mode, 1 | 2)
            && self
                .gpu
                .read32_at(crate::gpu::GP1_ADDR, self.cycles)
                .unwrap()
                & (1 << 25)
                == 0
        {
            self.gpu_dma_waiting_for_request = true;
            return None;
        }
        self.gpu_dma_waiting_for_request = false;
        self.gpu.note_dma_transfer_started();
        if sync_mode == 2 && self.gpu.experimental_dma_fifo_enabled() {
            self.experimental_gpu_list = Some(ExperimentalGpuList {
                address: self.dma.channels[2].base & (crate::ram::MASK & !3),
                next: 0,
                remaining: 0,
                word: 0,
                setup_cycles: 0,
                need_header: true,
                transfer: self.gpu_linked_list_transfer,
                headers: 0,
            });
            self.gpu_linked_list_transfer = self.gpu_linked_list_transfer.wrapping_add(1);
            return None;
        }
        let completion = match sync_mode {
            0 => self.dma_gpu_manual(direction_to_device),
            1 => self.dma_gpu_block(direction_to_device),
            2 => self.dma_gpu_linked_list(),
            _ => 0, // prohibited mode 3
        };
        self.service_gpu_irq();
        // The start bit stays set until the scheduled completion event
        // fires: software polling CHCR bit 24 during the transfer window
        // must read 1 until the IRQ fires.
        Some(completion)
    }

    fn dma_gpu_block(&mut self, to_device: bool) -> u32 {
        self.gpu_dma_wait = 0;
        let ch = self.dma.channels[2];
        let mut addr = ch.base & (crate::ram::MASK & !3);
        let bcr = ch.block_control;
        let block_size = bcr & 0xffff;
        // A block count of 0 is 65,536 blocks, not none (hwtest v2.1).
        let block_count = match (bcr >> 16) & 0xffff {
            0 => 0x1_0000,
            count => count,
        };
        let total_words = block_size
            .saturating_mul(block_count)
            .min(DMA_RUNAWAY_WORD_CAP);
        let upload_active = to_device && self.gpu.vram_upload_active();
        let step = if (ch.channel_control >> 1) & 1 != 0 {
            // Decrement mode -- rarely used for GPU but handle for safety.
            0xffff_fffcu32
        } else {
            4
        };
        if to_device {
            // Request mode: the GPU's DREQ holds the channel while its input
            // FIFO is full, so no word is lost.
            let paced = self.gpu.experimental_dma_fifo_enabled();
            let mut waited = 0u64;
            for _ in 0..total_words {
                if paced {
                    waited += self.gpu.make_dma_input_room();
                }
                let word = read_ram_u32(&self.ram[..], addr);
                self.gpu.gp0_push_dma(word);
                addr = addr.wrapping_add(step);
            }
            self.gpu.carry_dma_wait(waited);
            self.gpu_dma_wait = waited.min(u64::from(u32::MAX / 2)) as u32;
        } else {
            for _ in 0..total_words {
                let word = self
                    .gpu
                    .read32_at(crate::gpu::GP0_ADDR, self.cycles)
                    .unwrap_or(0);
                write_ram_u32(&mut self.ram[..], addr, word);
                self.ram_pages.touch((addr & crate::ram::MASK) as usize);
                addr = addr.wrapping_add(step);
            }
        }
        // Image uploads are gated by the GPU's request line. The public
        // silicon sweep uses a 2048-word A0h upload and varies BCR's block
        // shape from 1x2048 through 128x16; one word + ten arbitration
        // cycles per block, plus the calibrated fixed pipeline term, keeps
        // the whole sweep within a few percent. Command traffic keeps the
        // hardware-calibrated NOP command-traffic model.
        if to_device {
            let moving = if upload_active {
                gpu_upload_block_cycles(total_words, block_count)
            } else {
                gpu_command_block_cycles(total_words, block_count)
            };
            moving.saturating_add(self.gpu_dma_wait)
        } else {
            gpu_download_cycles(total_words)
        }
    }

    fn dma_gpu_manual(&mut self, to_device: bool) -> u32 {
        let ch = self.dma.channels[2];
        let mut addr = ch.base & (crate::ram::MASK & !3);
        let total_words = dma_count_16(ch.block_control & 0xffff);
        let upload_active = to_device && self.gpu.vram_upload_active();
        let step = if (ch.channel_control >> 1) & 1 != 0 {
            0xffff_fffc
        } else {
            4
        };

        if to_device {
            for _ in 0..total_words {
                let word = read_ram_u32(&self.ram[..], addr);
                self.gpu.gp0_push_dma(word);
                addr = addr.wrapping_add(step);
            }
        } else {
            for _ in 0..total_words {
                let word = self
                    .gpu
                    .read32_at(crate::gpu::GP0_ADDR, self.cycles)
                    .unwrap_or(0);
                write_ram_u32(&mut self.ram[..], addr, word);
                self.ram_pages.touch((addr & crate::ram::MASK) as usize);
                addr = addr.wrapping_add(step);
            }
        }

        if upload_active {
            gpu_upload_manual_cycles(total_words, ch.channel_control)
        } else {
            gpu_download_cycles(total_words)
        }
    }

    /// Recompute [`Bus::gpu_quiet_until`] from the current walk and FIFO.
    ///
    /// `known` is the span when the caller has it already (see
    /// `advance_cycles_slow`); verification mode checks it.
    fn refresh_gpu_quiet_until(&mut self, known: Option<u32>) {
        self.gpu_moving_until = 0;
        self.gpu_quiet_until = if self.experimental_gpu_list.is_some()
            && !self.limits.frozen()
            && !self.limits.on(crate::limits::GPU)
            && !self.gpu_dma_waiting_for_request
        {
            let quiet = match known {
                Some(quiet) => {
                    if VERIFY_BUS_CLOCK {
                        assert_eq!(quiet, self.gpu_list_quiet_cycles(u32::MAX));
                    }
                    quiet
                }
                None => self.gpu_list_quiet_cycles(u32::MAX),
            };
            match quiet {
                0 => {
                    // Not quiet now, and known so: until something changes
                    // the state, a zero-cycle advance only recomputes this.
                    self.gpu_quiet_zero_at = self.cycles;
                    self.cycles
                }
                quiet => self.cycles.saturating_add(u64::from(quiet)),
            }
        } else {
            0
        };
    }

    /// End of the quiet span the walk is in at the current cycle: the cached
    /// [`Bus::gpu_quiet_until`] when it is still ahead, the current cycle
    /// when the last refresh found no span here, else a recomputation.
    #[inline(always)]
    pub(crate) fn gpu_quiet_end(&self) -> u64 {
        if self.gpu_quiet_until > self.cycles {
            self.gpu_quiet_until
        } else if self.gpu_quiet_until != 0
            && self.gpu_quiet_until == self.cycles
            && self.gpu_quiet_zero_at == self.cycles
        {
            if VERIFY_BUS_CLOCK {
                assert_eq!(self.gpu_list_quiet_cycles(u32::MAX), 0);
            }
            self.cycles
        } else {
            self.cycles
                .saturating_add(u64::from(self.gpu_list_quiet_cycles(u32::MAX)))
        }
    }

    /// Verification mode: a zero-cycle advance that was skipped because the
    /// last refresh found no span at this cycle must indeed change nothing.
    #[inline(never)]
    fn verify_zero_advance_is_a_no_op(&self) {
        if self.gpu_quiet_zero_at == self.cycles && self.gpu_quiet_until != 0 {
            assert_eq!(self.gpu_list_quiet_cycles(u32::MAX), 0);
        }
    }

    /// One bus cycle of an active list walk: the clock, the GPU's credit, the
    /// walk's own step.
    #[inline(always)]
    fn step_gpu_list_cycle(&mut self) {
        self.cycles = self.cycles.wrapping_add(1);
        self.gpu.decay_busy(1);
        self.advance_experimental_gpu_list();
    }

    /// A run of up to `left` payload cycles of the list walk that the plain
    /// per-cycle loop would spend queueing one word each into a GPU FIFO that
    /// cannot run anything meanwhile (see [`Gpu::dma_push_run_len`]), applied
    /// at once. Returns the cycles it covered, 0 when the state is not such
    /// a run.
    fn gpu_list_push_run(&mut self, left: u32) -> u32 {
        let Some(list) = self.experimental_gpu_list.as_ref() else {
            return 0;
        };
        if list.remaining == 0
            || list.need_header
            || list.setup_cycles != 0
            || self.gpu_dma_overflow_drops
            || self.dma.channels[2].channel_control & (1 << 24) == 0
            || !self.dma.is_channel_enabled(2)
        {
            return 0;
        }
        let run = self.gpu.dma_push_run_len(list.remaining.min(left));
        if run == 0 {
            return 0;
        }
        if VERIFY_BUS_CLOCK {
            self.verify_gpu_list_push_run(run);
            return run;
        }
        let list = self.experimental_gpu_list.as_mut().expect("list");
        let mut addr = list.word;
        for _ in 0..run {
            self.gpu
                .dma_push_run_word(read_ram_u32(&self.ram[..], addr));
            addr = addr.wrapping_add(4);
        }
        list.word = addr;
        list.remaining -= run;
        self.cycles = self.cycles.wrapping_add(u64::from(run));
        self.gpu.decay_busy_quiet(u64::from(run));
        run
    }

    /// Verification mode for [`Bus::gpu_list_push_run`]: predict the state
    /// after `run` cycles, then run the plain per-cycle path and assert the
    /// two agree (the clock, the three credits, the whole input FIFO, the
    /// walk position, and that no GP0 command was executed).
    #[inline(never)]
    fn verify_gpu_list_push_run(&mut self, run: u32) {
        let list = self.experimental_gpu_list.as_ref().expect("list");
        let (word0, remaining0) = (list.word, list.remaining);
        let mut fifo = self.gpu.dma_input_fifo_snapshot();
        let mut addr = word0;
        for _ in 0..run {
            fifo.push((read_ram_u32(&self.ram[..], addr), true));
            addr = addr.wrapping_add(4);
        }
        let want_cycles = self.cycles.wrapping_add(u64::from(run));
        let want_credits = self.gpu.credits_after_decay(u64::from(run));
        let writes = self.gpu.gp0_write_count();
        for _ in 0..run {
            assert_eq!(self.gpu_list_quiet_cycles(1), 0, "run cycle was quiet");
            self.step_gpu_list_cycle();
        }
        let list = self.experimental_gpu_list.as_ref().expect("list after run");
        assert_eq!(list.word, addr);
        assert_eq!(list.remaining, remaining0 - run);
        assert_eq!(self.cycles, want_cycles);
        assert_eq!(self.gpu.credits(), want_credits);
        assert_eq!(self.gpu.dma_input_fifo_snapshot(), fifo);
        assert_eq!(self.gpu.gp0_write_count(), writes);
    }

    /// Cycles (at most `left`) over which `advance_experimental_gpu_list`
    /// would only count down its setup delay or keep waiting on a FIFO that
    /// cannot drain, and `Gpu::decay_busy(1)` would only decay credit.
    fn gpu_list_quiet_cycles(&self, left: u32) -> u32 {
        let Some(list) = self.experimental_gpu_list.as_ref() else {
            return 0;
        };
        if self.dma.channels[2].channel_control & (1 << 24) == 0 {
            return 0;
        }
        let list_quiet = if !self.dma.is_channel_enabled(2) {
            left
        } else if list.setup_cycles > 0 {
            list.setup_cycles.min(left)
        } else if list.need_header {
            if self.gpu.dma_fifo_requests_node() {
                0
            } else {
                left
            }
        } else if list.remaining > 0 {
            if !self.gpu_dma_overflow_drops && !self.gpu.dma_fifo_has_room() {
                left
            } else {
                0
            }
        } else {
            0
        };
        if list_quiet == 0 {
            return 0;
        }
        let gpu_quiet = self.gpu.fifo_quiet_cycles().min(u64::from(u32::MAX)) as u32;
        list_quiet.min(gpu_quiet)
    }

    /// A stop that changes direction or synchronisation while DMA2 is still
    /// walking a list. The F28 fault makes this worth tracing, but does not
    /// establish what a physical controller will do to the remaining words.
    #[inline]
    fn reprograms_live_gpu_list(&self, value: u32) -> bool {
        const START: u32 = 1 << 24;
        const SYNC: u32 = 3 << 9;
        let old = self.dma.channels[2].channel_control;
        old & (START | SYNC) == START | (2 << 9)
            && value & START == 0
            && (old ^ value) & (SYNC | 1) != 0
    }

    /// Deliver the rest of the node the list walker has already admitted.
    ///
    /// A DMA burst holds the bus until it ends, so the CPU's CHCR write that
    /// stops the list lands between nodes, never inside one. The walker here
    /// interleaves a word per cycle with the CPU, which would let the stop
    /// fall mid-node and leave half a packet in the GPU FIFO; the words the
    /// CPU then sends are absorbed into it and the command stream desyncs.
    fn finish_admitted_gpu_node(&mut self) {
        let Some(mut list) = self.experimental_gpu_list.take() else {
            return;
        };
        if !list.need_header {
            while list.remaining > 0 {
                let word = read_ram_u32(&self.ram[..], list.word);
                self.gpu.gp0_push_dma(word);
                list.word = list.word.wrapping_add(4);
                list.remaining -= 1;
            }
        }
        self.experimental_gpu_list = Some(list);
    }

    fn advance_experimental_gpu_list(&mut self) {
        if self.experimental_gpu_list.is_none() {
            return;
        }
        if self.dma.channels[2].channel_control & (1 << 24) == 0 {
            // The walk is dropped, not paused.
            self.experimental_gpu_list = None;
            return;
        }
        if !self.dma.is_channel_enabled(2) {
            return;
        }
        let Some(list) = self.experimental_gpu_list.as_mut() else {
            return;
        };
        if list.setup_cycles > 0 {
            list.setup_cycles -= 1;
        } else if list.need_header {
            // Reference DMA implementations sample DREQ between nodes,
            // not between every word in an admitted node's burst.
            if self.gpu.dma_fifo_requests_node()
                && self
                    .gpu
                    .read32_at(crate::gpu::GP1_ADDR, self.cycles)
                    .unwrap()
                    & (1 << 25)
                    != 0
            {
                assert!(
                    list.headers < 0x100_0000,
                    "experimental GPU linked-list cycle"
                );
                let header = read_ram_u32(&self.ram[..], list.address);
                list.headers += 1;
                if self.gpu_linked_list_log_enabled {
                    self.gpu_linked_list_log
                        .push((list.transfer, list.address, header));
                }
                list.remaining = header >> 24;
                if self.gpu_linked_list_fifo_guard && list.remaining > 16 {
                    panic!("GPU_LL_FIFO_CONTRACT: mode=linked-list node={:#010x} payload_words={}; opt-in packing diagnostic", list.address, list.remaining);
                }
                list.next = header & 0x00ff_ffff;
                list.word = list.address.wrapping_add(4);
                list.need_header = false;
                // A node with a payload keeps the reference-model setup
                // (not a silicon timing claim). An empty one is measured:
                // hwtest records 0x33/0x34 walk 256 and 1024 empty packets
                // in 2654 and 10509 clocks on a launch PAL console, a slope
                // of 10.23 a node. The header fetch and the hop to the next
                // node take a clock each here, which leaves 8.25 of setup:
                // eight, and a ninth on every fourth node (10.25 a node).
                list.setup_cycles = if list.remaining == 0 {
                    EMPTY_NODE_SETUP_CYCLES + u32::from(list.headers % 4 == 0)
                } else {
                    15
                };
            }
        } else if list.remaining > 0 {
            if !self.gpu_dma_overflow_drops && !self.gpu.dma_fifo_has_room() {
                // A node larger than the FIFO: the channel waits for the GPU
                // to drain rather than lose words (see the env switch).
                return;
            }
            let word = read_ram_u32(&self.ram[..], list.word);
            self.gpu.gp0_push_dma(word);
            list.word = list.word.wrapping_add(4);
            list.remaining -= 1;
        } else if list.next & 0x0080_0000 != 0 {
            // End of the list: the walk is done, the completion event is due.
            self.experimental_gpu_list = None;
            self.scheduler
                .schedule(crate::scheduler::EventSlot::GpuDma, self.cycles, 1);
        } else {
            list.address = list.next & (crate::ram::MASK & !3);
            list.need_header = true;
        }
    }

    fn dma_gpu_linked_list(&mut self) -> u32 {
        let mut addr = self.dma.channels[2].base & (crate::ram::MASK & !3);
        let transfer = self.gpu_linked_list_transfer;
        self.gpu_linked_list_transfer = self.gpu_linked_list_transfer.wrapping_add(1);
        // Count traversed headers and payload words, then apply the captured
        // DRAM-burst and per-node arbitration costs to the completion delay.
        let mut total_words: u32 = 0;
        let mut node_count: u32 = 0;
        // Bound the walk so a malformed list can't spin forever.
        for _ in 0..0x100_0000 {
            let header = read_ram_u32(&self.ram[..], addr);
            if self.gpu_linked_list_log_enabled {
                self.gpu_linked_list_log.push((transfer, addr, header));
            }
            node_count = node_count.saturating_add(1);
            let word_count = (header >> 24) & 0xff;
            // See docs/gpu-linked-list-diagnostic.md: this checks the 16-word
            // GPU FIFO payload envelope, not Sony's stricter total-size rule
            // for MargePrim (which includes the DMA tag). No overflow/drop
            // policy is inferred, and normal emulation remains unchanged.
            if self.gpu_linked_list_fifo_guard && word_count > 16 {
                panic!("GPU_LL_FIFO_CONTRACT: mode=linked-list transfer={transfer} node={addr:#010x} payload_words={word_count} fifo_payload_limit=16; opt-in packing diagnostic, not overflow simulation");
            }
            for i in 0..word_count {
                let word_addr = addr.wrapping_add(4 + i * 4);
                let word = read_ram_u32(&self.ram[..], word_addr);
                self.gpu.gp0_push_dma(word);
            }
            // Each node costs its payload word count plus one cycle for
            // the header fetch.
            total_words = total_words.saturating_add(word_count + 1);
            // End-of-chain: hardware uses *any* pointer with bit 23
            // set (0x800000) as the terminator, not just the common
            // 0x00FF_FFFF sentinel (PSX-SPX "DMA Channel 2").
            if (header & 0x800000) != 0 {
                return gpu_command_linked_cycles(total_words, node_count);
            }
            addr = header & 0x00ff_ffff;
        }
        gpu_command_linked_cycles(total_words, node_count)
    }

    /// Non-panicking byte read. Returns `None` for addresses outside
    /// any currently-mapped region. Diagnostic UIs (memory viewer,
    /// disassembler) use this to browse arbitrary ranges without
    /// crashing the emulator on unmapped addresses.
    ///
    /// Byte-granular reads of the GPU / timer / DMA / IRQ MMIO don't
    /// try to decompose the typed 32-bit registers -- they return the
    /// echo-buffer byte, which is fine for a diagnostic dump.
    /// Byte write that silently drops addresses outside mapped RAM /
    /// scratchpad. Used by HLE BIOS helpers (like `memset`) where
    /// a buggy guest program shouldn't panic the host.
    pub fn write8_safe(&mut self, virt: u32, value: u8) -> bool {
        let phys = to_physical(virt);
        if phys < memory::ram::MIRROR_END {
            self.ram[(phys as usize) % crate::ram::SIZE] = value;
            self.ram_pages.touch((phys as usize) % crate::ram::SIZE);
            true
        } else if (memory::scratchpad::BASE
            ..memory::scratchpad::BASE + memory::scratchpad::SIZE as u32)
            .contains(&phys)
        {
            self.scratchpad[(phys - memory::scratchpad::BASE) as usize] = value;
            true
        } else {
            false
        }
    }

    /// Side-effect-free byte read -- used by diagnostics (trace
    /// printer, parity oracle) that must not perturb peripheral
    /// state. Returns `None` for addresses that aren't backed by
    /// plain memory (CD-ROM FIFO, timers, etc.); the caller is
    /// expected to read those through [`Bus::read8`] if needed.
    pub fn try_read8(&self, virt: u32) -> Option<u8> {
        let phys = to_physical(virt);
        if phys < memory::ram::MIRROR_END {
            return Some(self.ram[(phys as usize) % crate::ram::SIZE]);
        }
        if (memory::scratchpad::BASE..memory::scratchpad::BASE + memory::scratchpad::SIZE as u32)
            .contains(&phys)
        {
            return Some(self.scratchpad[(phys - memory::scratchpad::BASE) as usize]);
        }
        if (memory::bios::BASE..memory::bios::BASE + memory::bios::SIZE as u32).contains(&phys) {
            return Some(self.bios[(phys - memory::bios::BASE) as usize]);
        }
        if (memory::io::BASE..memory::io::BASE + memory::io::SIZE as u32).contains(&phys) {
            return Some(self.io[(phys - memory::io::BASE) as usize]);
        }
        if (memory::expansion1::BASE..memory::expansion1::BASE + memory::expansion1::SIZE as u32)
            .contains(&phys)
        {
            return Some(0xff);
        }
        if (memory::expansion2::BASE..memory::expansion2::BASE + memory::expansion2::SIZE as u32)
            .contains(&phys)
        {
            return Some(0xff);
        }
        if (memory::expansion3::BASE..memory::expansion3::BASE + memory::expansion3::SIZE as u32)
            .contains(&phys)
        {
            return Some(0xff);
        }
        None
    }

    /// Read a 32-bit little-endian word from a virtual address.
    ///
    /// Panics on any address that does not resolve to a currently-mapped
    /// region. This is intentional -- unmapped reads during development
    /// should surface immediately, not return silent zeros.
    ///
    /// `&mut self` because some peripherals (notably CD-ROM) mutate on
    /// read -- popping response FIFOs, advancing data-transfer state.
    pub fn read8(&mut self, virt: u32) -> u8 {
        let phys = to_physical(virt);
        let value = self.read8_impl(virt, phys);
        let shift = (phys & 3) * 8;
        self.data_bus_latch =
            (self.data_bus_latch & !(0xff << shift)) | (u32::from(value) << shift);
        self.trace_mmio(MmioKind::R8, phys, value as u32);
        value
    }

    fn read8_impl(&mut self, virt: u32, phys: u32) -> u8 {
        if phys < memory::ram::MIRROR_END {
            return self.ram[(phys as usize) % crate::ram::SIZE];
        }
        if phys >= IO_SPACE_START {
            self.gpu_quiet_until = 0;
        }
        if CdRom::contains(phys) {
            return self.cdrom.read8(phys);
        }
        if let Some(offset) = scratchpad_offset(virt, phys) {
            return self.scratchpad[offset];
        }
        if (memory::bios::BASE..memory::bios::BASE + memory::bios::SIZE as u32).contains(&phys) {
            return self.bios[(phys - memory::bios::BASE) as usize];
        }
        if (memory::expansion1::BASE..memory::expansion1::BASE + memory::expansion1::SIZE as u32)
            .contains(&phys)
        {
            return 0xff;
        }
        if MemoryControl::contains(phys) {
            return self.memory_control.read(phys, AccessWidth::Byte) as u8;
        }
        if (IRQ_STAT_ADDR..IRQ_STAT_ADDR + 4).contains(&phys) {
            self.run_spu_to_current_cycle();
            return (self.irq.stat() >> ((phys & 3) * 8)) as u8;
        }
        if (IRQ_MASK_ADDR..IRQ_MASK_ADDR + 4).contains(&phys) {
            return (self.irq.mask() >> ((phys & 3) * 8)) as u8;
        }
        if Timers::contains(phys) {
            self.service_timers();
            let aligned = phys & !3;
            return (self.timers.read32(aligned) >> ((phys & 3) * 8)) as u8;
        }
        if Dma::contains(phys) {
            self.settle_dma_block_runs();
            return self.dma.read8(phys);
        }
        if let Some(value) = self.gpu.read32_at(phys & !3, self.cycles) {
            self.service_gpu_irq();
            return (value >> ((phys & 3) * 8)) as u8;
        }
        if Spu::contains(phys) {
            self.run_spu_to_current_cycle();
            let aligned = phys & !1;
            return (self.spu.read16_at(aligned, self.cycles) >> ((phys & 1) * 8)) as u8;
        }
        if Sio0::contains(phys) {
            self.service_sio0();
            return self.sio0.read8(phys).unwrap_or(0);
        }
        if Sio1::contains(phys) {
            // Halfword registers: pick the one holding this byte.
            return (self.sio1.read32(phys & !1) >> ((phys & 1) * 8)) as u8;
        }
        if crate::mdec::Mdec::contains(phys) {
            let aligned = phys & !3;
            return (self.mdec.read32_at(aligned, self.cycles) >> ((phys & 3) * 8)) as u8;
        }
        if (memory::io::BASE..memory::io::BASE + memory::io::SIZE as u32).contains(&phys) {
            return self.io[(phys - memory::io::BASE) as usize];
        }
        if (memory::expansion2::BASE..memory::expansion2::BASE + memory::expansion2::SIZE as u32)
            .contains(&phys)
        {
            return 0xff;
        }
        if (memory::expansion3::BASE..memory::expansion3::BASE + memory::expansion3::SIZE as u32)
            .contains(&phys)
        {
            return 0xff;
        }
        // Unmapped read on real hardware returns the last bus
        // value (essentially random from software's POV). Many
        // games have wild pointers here and there; panicking
        // would halt perfectly-good emulation. Return 0xFF so
        // software sees "no peripheral." Log once at non-trivial
        // addresses so a real bug doesn't hide in the noise.
        if self.log_unmapped_read_once(virt) {
            eprintln!("[bus] unmapped read8 @ virt={virt:#010x} phys={phys:#010x}");
        }
        0xff
    }

    /// Read a 16-bit little-endian half-word from a virtual address.
    /// Unmapped regions behave identically to [`Bus::read8`] (see the
    /// region-by-region notes there).
    ///
    /// `&mut self` for the same reason as `read8` -- peripheral-side
    /// effects.
    pub fn read16(&mut self, virt: u32) -> u16 {
        let phys = to_physical(virt);
        let value = self.read16_impl(virt, phys);
        let shift = (phys & 2) * 8;
        self.data_bus_latch =
            (self.data_bus_latch & !(0xffff << shift)) | (u32::from(value) << shift);
        self.trace_mmio(MmioKind::R16, phys, value as u32);
        value
    }

    fn read16_impl(&mut self, virt: u32, phys: u32) -> u16 {
        if phys < memory::ram::MIRROR_END {
            let off = (phys as usize) % crate::ram::SIZE;
            return u16::from_le_bytes([self.ram[off], self.ram[off + 1]]);
        }
        if phys >= IO_SPACE_START {
            self.gpu_quiet_until = 0;
        }
        if CdRom::contains(phys) {
            let byte = self.cdrom.read8(phys) as u16;
            return byte | (byte << 8);
        }
        if let Some(off) = scratchpad_offset(virt, phys) {
            return u16::from_le_bytes([self.scratchpad[off], self.scratchpad[off + 1]]);
        }
        if (memory::bios::BASE..memory::bios::BASE + memory::bios::SIZE as u32).contains(&phys) {
            let off = (phys - memory::bios::BASE) as usize;
            return u16::from_le_bytes([self.bios[off], self.bios[off + 1]]);
        }
        if (memory::expansion1::BASE..memory::expansion1::BASE + memory::expansion1::SIZE as u32)
            .contains(&phys)
        {
            return 0xffff;
        }
        if MemoryControl::contains(phys) {
            return self.memory_control.read(phys, AccessWidth::Half) as u16;
        }
        // Same rationale as in `write16_impl`: BIOS reads `I_STAT` /
        // `I_MASK` via `lhu` and would otherwise see the stale echo
        // buffer instead of the live interrupt-controller state.
        if (IRQ_STAT_ADDR..IRQ_STAT_ADDR + 4).contains(&phys) {
            self.run_spu_to_current_cycle();
            return (self.irq.stat() >> ((phys & 2) * 8)) as u16;
        }
        if (IRQ_MASK_ADDR..IRQ_MASK_ADDR + 4).contains(&phys) {
            return (self.irq.mask() >> ((phys & 2) * 8)) as u16;
        }
        // Timer registers are 16-bit on hardware; the BIOS's
        // counter-polling loop uses `lhu`. Without this dispatch the
        // counter reads zero from the io[] echo buffer and the loop
        // never sees the tick advance.
        if Timers::contains(phys) {
            self.service_timers();
            return self.timers.read32(phys) as u16;
        }
        if Dma::contains(phys) {
            self.settle_dma_block_runs();
            return self.dma.read16(phys);
        }
        if Spu::contains(phys) {
            self.run_spu_to_current_cycle();
            return self.spu.read16_at(phys, self.cycles);
        }
        if let Some(value) = self.gpu.read32_at(phys & !3, self.cycles) {
            self.service_gpu_irq();
            return (value >> ((phys & 2) * 8)) as u16;
        }
        if Sio0::contains(phys) {
            self.service_sio0();
            return self.sio0.read16(phys).unwrap_or(0);
        }
        if Sio1::contains(phys) {
            return self.sio1.read32(phys) as u16;
        }
        if crate::mdec::Mdec::contains(phys) {
            return (self.mdec.read32_at(phys & !3, self.cycles) >> ((phys & 2) * 8)) as u16;
        }
        if (memory::io::BASE..memory::io::BASE + memory::io::SIZE as u32).contains(&phys) {
            let off = (phys - memory::io::BASE) as usize;
            return u16::from_le_bytes([self.io[off], self.io[off + 1]]);
        }
        if (memory::expansion2::BASE..memory::expansion2::BASE + memory::expansion2::SIZE as u32)
            .contains(&phys)
        {
            return 0xffff;
        }
        if (memory::expansion3::BASE..memory::expansion3::BASE + memory::expansion3::SIZE as u32)
            .contains(&phys)
        {
            return 0xffff;
        }
        if self.log_unmapped_read_once(virt) {
            eprintln!("[bus] unmapped read16 @ virt={virt:#010x} phys={phys:#010x}");
        }
        0xffff
    }

    /// Read a 32-bit little-endian word from a virtual address. This is
    /// the instruction-fetch path.
    ///
    /// `&mut self` because CD-ROM byte reads (composited into a u32 for
    /// the rare case software word-accesses that range) mutate.
    #[inline]
    pub fn read32(&mut self, virt: u32) -> u32 {
        let phys = to_physical(virt);
        // RAM first, ahead of the telemetry hook, the MMIO trace, and
        // the peripheral dispatch cascade. Exact by address disjointness:
        // the telemetry ports live in expansion-2 and `is_mmio` covers
        // only the I/O window, so no RAM access ever hits either. This
        // is the hottest load in the emulator -- every instruction
        // fetch and almost every guest load lands here -- and inlining
        // just this arm into `Cpu::execute_one` skips an outlined call.
        if phys < memory::ram::MIRROR_END {
            let offset = (phys as usize) % crate::ram::SIZE;
            let value = read_u32_le(&self.ram[offset..]);
            self.data_bus_latch = value;
            return value;
        }
        let value = self.read32_impl(virt, phys);
        self.data_bus_latch = value;
        self.trace_mmio(MmioKind::R32, phys, value);
        value
    }

    /// Instruction-side word fetch used by uncached execution and I-cache
    /// fills. The R3000A's instruction path does not replace the CPU data-bus
    /// hold value that leaks into undriven MMIO lanes.
    pub(crate) fn read_instruction32(&mut self, virt: u32) -> u32 {
        let phys = to_physical(virt);
        if phys < memory::ram::MIRROR_END {
            let offset = (phys as usize) % crate::ram::SIZE;
            return read_u32_le(&self.ram[offset..]);
        }
        if (memory::bios::BASE..memory::bios::BASE + memory::bios::SIZE as u32).contains(&phys) {
            let offset = (phys - memory::bios::BASE) as usize;
            return read_u32_le(&self.bios[offset..]);
        }
        self.read32(virt)
    }

    /// Side-effect-free peek at a 32-bit instruction word. Returns
    /// `None` when `virt` isn't in RAM or BIOS -- those are the only
    /// places PS1 code ever executes from, so a `None` here is
    /// cheap to treat as "can't be a GTE cofun" at the call site.
    ///
    /// Used by [`crate::Cpu::should_take_interrupt`] -- see the
    /// "interrupts vs GTE" hardware bug workaround.
    #[inline]
    pub fn peek_instruction(&self, virt: u32) -> Option<u32> {
        let phys = to_physical(virt);
        if phys < memory::ram::MIRROR_END {
            let offset = (phys as usize) % crate::ram::SIZE;
            Some(read_u32_le(&self.ram[offset..]))
        } else if (memory::bios::BASE..memory::bios::BASE + memory::bios::SIZE as u32)
            .contains(&phys)
        {
            let offset = (phys - memory::bios::BASE) as usize;
            Some(read_u32_le(&self.bios[offset..]))
        } else {
            None
        }
    }

    fn read32_impl(&mut self, virt: u32, phys: u32) -> u32 {
        if let Some(value) = self.telemetry.observe_read32(phys, self.cycles) {
            return value;
        }
        if phys < memory::ram::MIRROR_END {
            let offset = (phys as usize) % crate::ram::SIZE;
            return read_u32_le(&self.ram[offset..]);
        }
        if phys >= IO_SPACE_START {
            self.gpu_quiet_until = 0;
        }

        if let Some(offset) = scratchpad_offset(virt, phys) {
            return read_u32_le(&self.scratchpad[offset..]);
        }

        if (memory::bios::BASE..memory::bios::BASE + memory::bios::SIZE as u32).contains(&phys) {
            let offset = (phys - memory::bios::BASE) as usize;
            return read_u32_le(&self.bios[offset..]);
        }

        if (memory::expansion1::BASE..memory::expansion1::BASE + memory::expansion1::SIZE as u32)
            .contains(&phys)
        {
            return 0xffff_ffff;
        }

        if MemoryControl::contains(phys) {
            return self.memory_control.read(phys, AccessWidth::Word);
        }
        if phys == memory_timing::RAM_SIZE_ADDR {
            return self.memory_control.ram_size();
        }

        if phys == IRQ_STAT_ADDR {
            return self.read32_irq_stat();
        }
        if phys == IRQ_MASK_ADDR {
            return self.read32_irq_mask();
        }
        if Timers::contains(phys) {
            return self.read32_timers(phys);
        }
        if Dma::contains(phys) {
            return self.read32_dma(phys);
        }
        if let Some(v) = self.gpu.read32_at(phys, self.cycles) {
            self.service_gpu_irq();
            return v;
        }
        if Spu::contains(phys) {
            self.run_spu_to_current_cycle();
            return self.spu.read32_at(phys, self.cycles);
        }
        if Sio0::contains(phys) {
            return self.read32_sio0(phys);
        }
        if Sio1::contains(phys) {
            return self.sio1.read32(phys);
        }
        if CdRom::contains(phys) {
            // The CD controller is attached through an 8-bit bridge. Wider
            // CPU reads sample the selected byte port on every active lane.
            let byte = self.cdrom.read8(phys) as u32;
            return byte * 0x0101_0101;
        }
        if crate::mdec::Mdec::contains(phys) {
            return self.mdec.read32_at(phys, self.cycles);
        }

        if (memory::io::BASE..memory::io::BASE + memory::io::SIZE as u32).contains(&phys) {
            let offset = (phys - memory::io::BASE) as usize;
            return read_u32_le(&self.io[offset..]);
        }

        if (memory::expansion2::BASE..memory::expansion2::BASE + memory::expansion2::SIZE as u32)
            .contains(&phys)
            || (memory::expansion3::BASE
                ..memory::expansion3::BASE + memory::expansion3::SIZE as u32)
                .contains(&phys)
        {
            return 0xffff_ffff;
        }

        if self.log_unmapped_read_once(virt) {
            eprintln!("[bus] unmapped read32 @ virt={virt:#010x} phys={phys:#010x}");
        }
        0xffff_ffff
    }

    /// Write a 32-bit little-endian word to a virtual address.
    ///
    /// - **RAM / scratchpad**: committed to the backing storage.
    /// - **BIOS ROM**: silently dropped (ROM is read-only).
    /// - **Cache-control register** `0xFFFE_0130`: normally intercepted
    ///   by the CPU; silently dropped here as a defensive fallback for
    ///   direct bus clients.
    /// - **MMIO window** `0x1F80_1000..0x1F80_2000`: silently dropped
    ///   for now. Individual peripheral stubs will attach as we add
    ///   them; until then, BIOS's memory-controller init writes are
    ///   no-ops for architectural parity.
    #[inline]
    pub fn write32(&mut self, virt: u32, value: u32) {
        if virt == memory::cache_control::ADDR {
            return;
        }

        let phys = to_physical(virt);
        // RAM-first fast path; see `read32` for the exactness argument
        // (every telemetry / trace / peripheral address is outside RAM).
        if phys < memory::ram::MIRROR_END {
            let offset = (phys as usize) % crate::ram::SIZE;
            self.ram[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            self.ram_pages.touch(offset);
            return;
        }
        self.trace_mmio(MmioKind::W32, phys, value);
        self.write32_impl(virt, phys, value);
    }

    /// Whether a conformance hit (`crate::conformance`) waits for the PC of
    /// the instruction that caused it; the CPU then calls
    /// [`Bus::attribute_conformance`] after that instruction.
    #[inline(always)]
    #[must_use]
    pub fn conformance_wants_pc(&self) -> bool {
        self.cdrom.conformance.wants_pc()
            || self.mdec.conformance.wants_pc()
            || self.conformance_gpu_site.wants_pc()
    }

    /// The PC of the instruction after which [`Bus::conformance_wants_pc`]
    /// was true.
    #[cold]
    pub fn attribute_conformance(&mut self, pc: u32) {
        self.cdrom.conformance.attribute(pc);
        self.mdec.conformance.attribute(pc);
        self.conformance_gpu_site
            .attribute(pc, self.gpu.gp0_irq_command_count());
    }

    /// The conformance check's result for the run so far.
    #[must_use]
    pub fn conformance_report(&self) -> crate::conformance::Report {
        use crate::conformance::{Finding, Report, Rule};
        let findings = Rule::ALL
            .iter()
            .map(|&rule| {
                let (hits, first_pc) = if rule == Rule::GpuIrqCommand {
                    let hits = self.gpu.gp0_irq_command_count();
                    (hits, self.conformance_gpu_site.pc().filter(|_| hits != 0))
                } else {
                    let tally = if rule == Rule::MdecStatusBeforeFeed {
                        &self.mdec.conformance
                    } else {
                        &self.cdrom.conformance
                    };
                    (tally.hits(rule), tally.first_pc(rule))
                };
                Finding::new(rule, hits, first_pc)
            })
            .collect();
        Report::new(findings, self.cdrom.conformance.checked_count())
            .with_mdec_commands(self.mdec.conformance.checked_count())
    }

    /// CPU `SW` transaction. Unlike host-side initialization through
    /// [`Bus::write32`], an architectural store drives the data-bus latch.
    /// GP0 writes additionally stall behind queued GPU execution work: on
    /// silicon the store itself blocks once the input path is occupied even
    /// though DMA-ready GPUSTAT.28 can remain high for CPU-fed rendering.
    pub(crate) fn cpu_write32(&mut self, virt: u32, value: u32) {
        self.thaw_limits_for_io(virt);
        self.data_bus_latch = value;
        let store_stall = self.cpu_write_stalls(virt, AccessWidth::Word);
        self.add_cycles(store_stall);
        if to_physical(virt) < memory::ram::MIRROR_END {
            // The write buffer's drain time was set when the store was queued.
        }
        #[cfg(feature = "conformance")]
        if matches!(to_physical(virt), crate::gpu::GP0_ADDR | DMA2_CHCR_ADDR) {
            self.conformance_gpu_site
                .store(self.gpu.gp0_irq_command_count());
        }
        if to_physical(virt) == crate::gpu::GP0_ADDR {
            self.gpu_quiet_until = 0;
            if !self.gpu.note_cpu_gp0_arrival() {
                // Strict-FIFO mode: silicon loses the word outright, and a
                // lost word stalls nothing.
                return;
            }
            let stall = self.gpu.cpu_gp0_write_stall();
            self.add_cycles(stall);
        }
        self.write32(virt, value);
    }

    fn write32_impl(&mut self, virt: u32, phys: u32, value: u32) {
        if phys >= IO_SPACE_START {
            self.gpu_quiet_until = 0;
        }
        if self.telemetry.observe_write32(phys, value, self.cycles) {
            return;
        }
        if MemoryControl::contains(phys) {
            self.memory_control.write(phys, AccessWidth::Word, value);
            return;
        }
        if phys == memory_timing::RAM_SIZE_ADDR {
            self.memory_control.set_ram_size(value);
            return;
        }
        if phys == IRQ_STAT_ADDR {
            self.write32_irq_stat(value);
            return;
        }
        if phys == IRQ_MASK_ADDR {
            self.write32_irq_mask(value);
            return;
        }
        if Timers::contains(phys) {
            // Advance pre-write so an in-flight tick fires its IRQ
            // before the write resets / re-arms the counter, then
            // perform the write.
            self.service_timers();
            self.timers.write32(phys, value, self.cycles);
            return;
        }
        if Dma::contains(phys) {
            self.settle_dma_block_runs_for_write(phys);
            if phys == Dma::BASE + 0x28
                && self.reprograms_live_gpu_list(value)
                && crate::env_flag!("PSOXIDE_TRACE_GPU_STOP")
            {
                let ch = self.dma.channels[2];
                eprintln!(
                    "[gpu-list-stop] cycle={} chcr={:08x}->{value:08x} madr={:06x} bcr={:08x} walking={}",
                    self.cycles, ch.channel_control, ch.base, ch.block_control,
                    self.experimental_gpu_list.is_some()
                );
            }
            if self.dma.write32(phys, value) {
                self.irq.raise(IrqSource::Dma);
            }
            // Only a CHCR write with bit 24 set starts a transfer, and it
            // runs ONLY channel N, not a sweep across all channels.
            //
            // Earlier we called `maybe_run_dma()` (iterates every
            // channel) on every CHCR trigger. If another channel's
            // transfer was still in-flight (start bit still set,
            // awaiting its scheduled completion), the sweep re-ran
            // it, scheduling a second completion that overwrote the
            // first. Example caught by `probe_dma_schedules`:
            // writing channel 6's CHCR at cycle 46246689 re-ran
            // channel 2's in-flight DMA, pushing its IRQ target from
            // 46247457 to 46247720 -- which is exactly the -2488-
            // cycle drift `probe_cycle_first_divergence` flagged at
            // step 19474544.
            let offset = phys.wrapping_sub(Dma::BASE);
            let field = offset & 0xf;
            let is_chcr_write = field == 0x8;
            let start_bit_set = value & (1 << 24) != 0;
            if is_chcr_write && start_bit_set {
                let channel = ((offset & 0x70) >> 4) as usize;
                self.run_dma_channel(channel);
            } else if is_chcr_write {
                // A stop write ends any busy span the debug counters track.
                let channel = ((offset & 0x70) >> 4) as usize;
                if channel == 2 {
                    self.finish_admitted_gpu_node();
                }
                if let Some(start) = self
                    .dma_active_since
                    .get_mut(channel)
                    .and_then(Option::take)
                {
                    self.dma_busy_cycles[channel] = self.dma_busy_cycles[channel]
                        .saturating_add(self.cycles.saturating_sub(start));
                }
            }
            return;
        }
        if phys & !3 == crate::gpu::GP1_ADDR {
            self.settle_lazy_timers();
        }
        if self.gpu.write32_at(phys, value, self.cycles) {
            self.service_gpu_irq();
            if phys == crate::gpu::GP1_ADDR && (value >> 24) == 0x08 {
                if value & (1 << 3) != 0 {
                    self.set_pal_mode();
                } else {
                    self.set_ntsc_mode();
                }
            }
            return;
        }
        if Spu::contains(phys) {
            self.run_spu_to_current_cycle();
            self.spu.write32_at(phys, value, self.cycles);
            self.service_spu_irq();
            return;
        }
        if Sio0::contains(phys) {
            self.service_sio0();
            self.sio0.write32_at(phys, value, self.cycles);
            self.service_sio0();
            return;
        }
        if Sio1::contains(phys) {
            self.sio1.write16(phys, value as u16);
            return;
        }
        if CdRom::contains(phys) {
            self.write_cdrom_lanes(phys, value, 4);
            return;
        }
        if crate::mdec::Mdec::contains(phys) {
            self.mdec.write32_at(phys, value, self.cycles);
            self.service_mdec_dma_request();
            return;
        }

        let bytes = value.to_le_bytes();

        if phys < memory::ram::MIRROR_END {
            let offset = (phys as usize) % crate::ram::SIZE;
            self.ram[offset..offset + 4].copy_from_slice(&bytes);
            self.ram_pages.touch(offset);
            return;
        }

        if let Some(offset) = scratchpad_offset(virt, phys) {
            self.scratchpad[offset..offset + 4].copy_from_slice(&bytes);
            return;
        }

        if (memory::io::BASE..memory::io::BASE + memory::io::SIZE as u32).contains(&phys) {
            let offset = (phys - memory::io::BASE) as usize;
            self.io[offset..offset + 4].copy_from_slice(&bytes);
            return;
        }

        if (memory::expansion2::BASE..memory::expansion2::BASE + memory::expansion2::SIZE as u32)
            .contains(&phys)
        {
            return;
        }

        if (memory::expansion3::BASE..memory::expansion3::BASE + memory::expansion3::SIZE as u32)
            .contains(&phys)
        {
            return;
        }

        if (memory::bios::BASE..memory::bios::BASE + memory::bios::SIZE as u32).contains(&phys) {
            return;
        }

        if self.log_unmapped_write_once(virt) {
            eprintln!(
                "[bus] unmapped write32 @ virt={virt:#010x} phys={phys:#010x} value={value:#010x}"
            );
        }
    }

    /// Write a byte to a virtual address. Unmapped writes in MMIO /
    /// expansion / BIOS ranges are silently dropped (same rationale as
    /// [`Bus::write32`]).
    pub fn write8(&mut self, virt: u32, value: u8) {
        let phys = to_physical(virt);
        self.trace_mmio(MmioKind::W8, phys, value as u32);
        self.write8_impl(virt, phys, value);
    }

    /// CPU `SB` transaction. The RAM byte lane receives only the low byte, but
    /// the R3000A still drives all 32 source-register bits on the peripheral
    /// bus. Several PS1 devices ignore byte enables and latch that complete
    /// word; direct bus clients keep using [`Bus::write8`] for an actual byte.
    pub(crate) fn cpu_write8(&mut self, virt: u32, source: u32) {
        self.thaw_limits_for_io(virt);
        self.data_bus_latch = source;
        let store_stall = self.cpu_write_stalls(virt, AccessWidth::Byte);
        self.add_cycles(store_stall);
        let phys = to_physical(virt);
        if phys < memory::ram::MIRROR_END {
            // The write buffer's drain time was set when the store was queued.
        }
        self.trace_mmio(MmioKind::W8, phys, source & 0xff);
        if !self.cpu_write_narrow_mmio(virt, phys, source, AccessWidth::Byte) {
            self.write8_impl(virt, phys, source as u8);
        }
    }

    /// CPU `SH` transaction; see [`Bus::cpu_write8`] for why `source` retains
    /// the complete GPR value even though RAM consumes only its low halfword.
    pub(crate) fn cpu_write16(&mut self, virt: u32, source: u32) {
        self.thaw_limits_for_io(virt);
        self.data_bus_latch = source;
        let store_stall = self.cpu_write_stalls(virt, AccessWidth::Half);
        self.add_cycles(store_stall);
        let phys = to_physical(virt);
        if phys < memory::ram::MIRROR_END {
            // The write buffer's drain time was set when the store was queued.
        }
        self.trace_mmio(MmioKind::W16, phys, source & 0xffff);
        if !self.cpu_write_narrow_mmio(virt, phys, source, AccessWidth::Half) {
            self.write16_impl(virt, phys, source as u16);
        }
    }

    fn cpu_write_narrow_mmio(
        &mut self,
        virt: u32,
        phys: u32,
        source: u32,
        width: AccessWidth,
    ) -> bool {
        // On-die 32-bit registers ignore byte enables and latch the complete
        // CPU data bus (silicon: `cpu/io-access-bitwidth`). The CPU aligns
        // store data to the lanes the address selects, so a store to byte
        // 1..3 of a register arrives as the source word shifted by the byte
        // offset, with zero below it.
        if phys >= IO_SPACE_START {
            self.gpu_quiet_until = 0;
        }
        let word = source << ((phys & 3) * 8);
        // The SPU and both serial ports are 16-bit devices: an odd byte store
        // arrives on the high lane of its halfword.
        let half = (source << ((phys & 1) * 8)) as u16;
        if (IRQ_STAT_ADDR..IRQ_STAT_ADDR + 4).contains(&phys) {
            self.run_spu_to_current_cycle();
            self.irq.write_stat_at(word, self.cycles);
            return true;
        }
        if (IRQ_MASK_ADDR..IRQ_MASK_ADDR + 4).contains(&phys) {
            self.irq.write_mask_at(word, self.cycles);
            return true;
        }
        if Timers::contains(phys) {
            self.service_timers();
            if crate::env_flag!("PSOXIDE_TRACE_TIMERS")
                && (phys - Timers::BASE) % Timers::STRIDE == 4
            {
                eprintln!(
                    "[timers] mode-write t{} value={:04x} cycle={} next-vblank={} period={}",
                    (phys - Timers::BASE) / Timers::STRIDE,
                    word & 0xffff,
                    self.cycles,
                    self.next_vblank_cycle(),
                    self.vblank_period
                );
            }
            self.timers.write32(phys & !3, word, self.cycles);
            return true;
        }
        if Dma::contains(phys) {
            // Reuse the normal word path so CHCR side effects and IRQ
            // behavior remain centralized.
            self.write32_impl(virt, phys & !3, word);
            return true;
        }
        if MemoryControl::contains(phys) {
            self.memory_control
                .write(phys & !3, AccessWidth::Word, word);
            return true;
        }
        if phys == memory_timing::RAM_SIZE_ADDR {
            self.memory_control.set_ram_size(source);
            return true;
        }
        if Spu::contains(phys) {
            // psx-spx "SPU Bus-Width": byte stores to odd addresses are
            // ignored; even ones write the low source halfword.
            if width == AccessWidth::Byte && phys & 1 != 0 {
                return true;
            }
            self.run_spu_to_current_cycle();
            self.spu.write16_at(phys & !1, source as u16, self.cycles);
            self.service_spu_irq();
            return true;
        }
        if Sio0::contains(phys) {
            self.service_sio0();
            self.sio0.write16_at(phys & !1, half, self.cycles);
            self.service_sio0();
            return true;
        }
        if Sio1::contains(phys) {
            self.sio1.write16(phys & !1, half);
            return true;
        }
        if CdRom::contains(phys) {
            self.write_cdrom_lanes(phys, source, if width == AccessWidth::Byte { 1 } else { 2 });
            return true;
        }
        let aligned = phys & !3;
        if aligned == crate::gpu::GP1_ADDR {
            self.settle_lazy_timers();
        }
        if self.gpu.write32_at(aligned, word, self.cycles) {
            self.service_gpu_irq();
            return true;
        }
        if crate::mdec::Mdec::contains(phys) {
            self.mdec.write32_at(aligned, word, self.cycles);
            self.service_mdec_dma_request();
            return true;
        }
        false
    }

    fn write_cdrom_lanes(&mut self, phys: u32, value: u32, lanes: u32) {
        for lane in 0..lanes {
            let byte = (value >> (lane * 8)) as u8;
            // The CD-ROM controller is an 8-bit peripheral. A wider CPU
            // store repeats its byte lanes onto the selected port rather than
            // walking across the four adjacent CD-ROM registers. Real-hardware
            // bit-width probes depend on the final lane becoming the new index.
            if self.cdrom.write8_at(phys, byte, self.cycles) {
                self.irq.raise(IrqSource::Cdrom);
            }
        }
    }

    fn write8_impl(&mut self, virt: u32, phys: u32, value: u8) {
        // Preserve this host helper's byte-lane behavior while observing time;
        // architectural SB uses cpu_write_narrow_mmio's full source word.
        if Spu::contains(phys) || phys == IRQ_STAT_ADDR {
            self.run_spu_to_current_cycle();
        }
        if phys < memory::ram::MIRROR_END {
            self.ram[(phys as usize) % crate::ram::SIZE] = value;
            self.ram_pages.touch((phys as usize) % crate::ram::SIZE);
            return;
        }
        if phys >= IO_SPACE_START {
            self.gpu_quiet_until = 0;
        }
        // Expansion-2 debug console char-out at 0x1F802080: the port the
        // public test suites print to (the ps1-tests programs, homebrew).
        // Forward to stdout so their console-verified corpora run
        // headless with a capturable TTY.
        if phys == 0x1f80_2080 {
            use std::io::Write;
            if let Some(watch) = self.console_watch.as_mut() {
                watch.push(value);
            }
            let mut out = std::io::stdout().lock();
            let _ = out.write_all(&[value]);
            if value == b'\n' {
                let _ = out.flush();
            }
            return;
        }
        if let Some(offset) = scratchpad_offset(virt, phys) {
            self.scratchpad[offset] = value;
            return;
        }
        if MemoryControl::contains(phys) {
            self.memory_control
                .write(phys, AccessWidth::Byte, value as u32);
            return;
        }
        // CDROM is byte-addressed (4 registers, each switching meaning by
        // index). Without this dispatch the BIOS's `sb` to 1F801800..1803
        // ends up in the io[] echo buffer and the CDROM module never sees
        // the index switch / param push / command write -- so commands are
        // silently dropped, no IRQ ever fires, and the BIOS stalls in the
        // event-wait loop after the Sony intro.
        if CdRom::contains(phys) {
            // Thread `self.cycles` through so the CDROM scheduler
            // anchors response-IRQ deadlines on the exact cycle at
            // the cmd-port write.
            if self.cdrom.write8_at(phys, value, self.cycles) {
                self.irq.raise(IrqSource::Cdrom);
            }
            return;
        }
        if Dma::contains(phys) {
            self.settle_dma_block_runs_for_write(phys);
            if self.dma.write8(phys, value) {
                self.irq.raise(IrqSource::Dma);
            }
            return;
        }
        if Sio0::contains(phys) {
            self.service_sio0();
            self.sio0.write8_at(phys, value, self.cycles);
            self.service_sio0();
            return;
        }
        if Sio1::contains(phys) {
            self.sio1.write16(phys & !1, value as u16);
            return;
        }
        if (memory::io::BASE..memory::io::BASE + memory::io::SIZE as u32).contains(&phys) {
            self.io[(phys - memory::io::BASE) as usize] = value;
            return;
        }
        if (memory::expansion2::BASE..memory::expansion2::BASE + memory::expansion2::SIZE as u32)
            .contains(&phys)
        {
            return;
        }
        if (memory::expansion3::BASE..memory::expansion3::BASE + memory::expansion3::SIZE as u32)
            .contains(&phys)
        {
            return;
        }
        if (memory::bios::BASE..memory::bios::BASE + memory::bios::SIZE as u32).contains(&phys) {
            return;
        }
        if self.log_unmapped_write_once(virt) {
            eprintln!(
                "[bus] unmapped write8 @ virt={virt:#010x} phys={phys:#010x} value={value:#04x}"
            );
        }
    }

    /// Write a 16-bit half-word to a virtual address. Same unmapped-region
    /// policy as [`Bus::write32`].
    pub fn write16(&mut self, virt: u32, value: u16) {
        let phys = to_physical(virt);
        self.trace_mmio(MmioKind::W16, phys, value as u32);
        self.write16_impl(virt, phys, value);
    }

    fn write16_impl(&mut self, virt: u32, phys: u32, value: u16) {
        let bytes = value.to_le_bytes();
        if phys < memory::ram::MIRROR_END {
            let off = (phys as usize) % crate::ram::SIZE;
            self.ram[off..off + 2].copy_from_slice(&bytes);
            self.ram_pages.touch(off);
            return;
        }
        if phys >= IO_SPACE_START {
            self.gpu_quiet_until = 0;
        }
        if let Some(off) = scratchpad_offset(virt, phys) {
            self.scratchpad[off..off + 2].copy_from_slice(&bytes);
            return;
        }
        if MemoryControl::contains(phys) {
            self.memory_control
                .write(phys, AccessWidth::Half, value as u32);
            return;
        }
        if CdRom::contains(phys) {
            self.write_cdrom_lanes(phys, value as u32, 2);
            return;
        }
        // The BIOS uses `sh` (16-bit store) to write `I_MASK` and ack
        // `I_STAT`. Without this dispatch the value lands in the io[]
        // echo buffer and the IRQ controller never sees it -- meaning
        // mask stays 0 and pending() always returns false, so no IRQ
        // exception is ever taken.
        if phys == IRQ_STAT_ADDR {
            self.run_spu_to_current_cycle();
            self.irq.write_stat_at(value as u32, self.cycles);
            return;
        }
        if phys == IRQ_MASK_ADDR {
            self.irq.write_mask_at(value as u32, self.cycles);
            return;
        }
        // Timer registers are 16-bit on hardware.
        if Timers::contains(phys) {
            self.service_timers();
            self.timers.write32(phys, value as u32, self.cycles);
            return;
        }
        if Dma::contains(phys) {
            self.settle_dma_block_runs_for_write(phys);
            if self.dma.write16(phys, value) {
                self.irq.raise(IrqSource::Dma);
            }
            return;
        }
        if Spu::contains(phys) {
            self.run_spu_to_current_cycle();
            self.spu.write16_at(phys, value, self.cycles);
            self.service_spu_irq();
            return;
        }
        if Sio0::contains(phys) {
            self.service_sio0();
            self.sio0.write16_at(phys, value, self.cycles);
            self.service_sio0();
            return;
        }
        if Sio1::contains(phys) {
            self.sio1.write16(phys, value);
            return;
        }
        if phys & !3 == crate::gpu::GP1_ADDR {
            self.settle_lazy_timers();
        }
        if self.gpu.write32_at(phys & !3, value as u32, self.cycles) {
            self.service_gpu_irq();
            return;
        }
        if crate::mdec::Mdec::contains(phys) {
            self.mdec.write32_at(phys & !3, value as u32, self.cycles);
            self.service_mdec_dma_request();
            return;
        }
        if (memory::io::BASE..memory::io::BASE + memory::io::SIZE as u32).contains(&phys) {
            let off = (phys - memory::io::BASE) as usize;
            self.io[off..off + 2].copy_from_slice(&bytes);
            return;
        }
        if (memory::expansion2::BASE..memory::expansion2::BASE + memory::expansion2::SIZE as u32)
            .contains(&phys)
        {
            return;
        }
        if (memory::expansion3::BASE..memory::expansion3::BASE + memory::expansion3::SIZE as u32)
            .contains(&phys)
        {
            return;
        }
        if (memory::bios::BASE..memory::bios::BASE + memory::bios::SIZE as u32).contains(&phys) {
            return;
        }
        if self.log_unmapped_write_once(virt) {
            eprintln!(
                "[bus] unmapped write16 @ virt={virt:#010x} phys={phys:#010x} value={value:#06x}"
            );
        }
    }
}

/// Resolve a scratchpad access to its in-scratchpad byte offset, honoring
/// the segment rule. The scratchpad is the CPU D-cache repurposed as fast
/// RAM, so it answers only through cached segments (KUSEG, KSEG0). A KSEG1
/// access is uncached and bypasses the cache, so on hardware it never
/// reaches the scratchpad; model that as unmapped. Returns `None` for a
/// non-scratchpad physical address or any KSEG1 virtual address.
#[inline]
fn scratchpad_offset(virt: u32, phys: u32) -> Option<usize> {
    // KSEG1 spans 0xA000_0000..0xC000_0000 (uncached).
    if (0xa000_0000..0xc000_0000).contains(&virt) {
        return None;
    }
    let base = memory::scratchpad::BASE;
    if (base..base + memory::scratchpad::SIZE as u32).contains(&phys) {
        Some((phys - base) as usize)
    } else {
        None
    }
}

#[inline]
fn read_u32_le(bytes: &[u8]) -> u32 {
    // One bounds check and one load; indexing the four bytes separately
    // compiled to four byte loads on the per-instruction fetch paths.
    u32::from_le_bytes(bytes[..4].try_into().expect("four bytes"))
}

#[inline]
fn dma_count_16(raw: u32) -> u32 {
    match raw & 0xffff {
        0 => 0x1_0000,
        count => count,
    }
}

/// Completion delay for block-mode GPU command traffic (as opposed to A0h
/// image data). Main RAM DMA hyper-page mode costs about 17 clocks per 16
/// words; each BCR block then crosses the GPU request arbiter once.
#[inline]
fn gpu_command_block_cycles(total_words: u32, block_count: u32) -> u32 {
    total_words
        .saturating_add(total_words.div_ceil(16))
        .saturating_add(block_count.saturating_mul(10))
        .saturating_add(5)
}

/// Linked-list command traffic pays the same DRAM burst slope plus a per-node
/// header/pointer arbitration cost.
///
/// hwtest v1.22 walks lists of empty packets, which is what every unused
/// ordering-table slot is: 2634 clocks for 256 and 10516 for 1024 on a launch
/// PAL console, 10.27 a node either way, of which the header word and its
/// burst share are 1.06. That leaves 9.2 for arbitration, not the 15 this
/// used to charge. The same capture's two-node 258-word list (record `0x6B`)
/// reads 324, which this now gives as 325 where it gave 337.
#[inline]
fn gpu_command_linked_cycles(total_words: u32, node_count: u32) -> u32 {
    total_words
        .saturating_add(total_words.div_ceil(16))
        .saturating_add(node_count.saturating_mul(9))
        .saturating_add(node_count / 5)
        .saturating_add(5)
}

/// Completion delay for a mode-1 RAM-to-GPU A0h image upload.
///
/// Fitted to the 65 block shapes in JaCzekanski/ps1-tests build-158's
/// `dma/chopping` real-console log. The source transfers approximately one
/// word per cycle and pays about ten GPU-DREQ arbitration cycles per block.
/// The 250-cycle term is the fixed upload/FIFO pipeline cost after removing
/// the test harness's timer and polling overhead.
#[inline]
fn gpu_upload_block_cycles(total_words: u32, block_count: u32) -> u32 {
    total_words
        .saturating_add(block_count.saturating_mul(10))
        .saturating_add(250)
}

/// Completion delay for a mode-0 RAM-to-GPU A0h image upload.
///
/// Without chopping the public 2048-word silicon capture takes 2196 cycles
/// including about 25 cycles of timer/polling harness, hence `words + 123`.
/// Chopping alternates `2^N` DMA words with `2^M` CPU clocks and pays six
/// arbitration clocks per window.
#[inline]
fn gpu_upload_manual_cycles(total_words: u32, channel_control: u32) -> u32 {
    let base = total_words.saturating_add(123);
    if channel_control & (1 << 8) == 0 {
        return base;
    }

    let dma_window = 1u32 << ((channel_control >> 16) & 7);
    let cpu_window = 1u32 << ((channel_control >> 20) & 7);
    let windows = total_words.div_ceil(dma_window);
    // Two corners in the silicon sweep pay one extra arbitration clock per
    // window. Keep them explicit instead of perturbing the regular model:
    // the other 62 combinations follow the six-clock rule closely.
    let extra_arbitration =
        (dma_window == 2 && cpu_window == 1) || (dma_window == 1 && cpu_window == 2);
    let arbitration = if extra_arbitration { 7 } else { 6 };
    base.saturating_add(windows.saturating_mul(arbitration + cpu_window))
}

/// Completion delay for a GPU-to-RAM packed-pixel download.
///
/// JaCzekanski/ps1-tests build-158's `gpu/bandwidth` capture transfers a
/// 320×240 16bpp image 400 times. Its 15,770 HBlank duration resolves to
/// roughly 2.195 CPU cycles per 32-bit GPUREAD word after subtracting the
/// command/poll harness. This path is intentionally independent from the
/// faster RAM-to-GPU upload request cadence.
#[inline]
fn gpu_download_cycles(total_words: u32) -> u32 {
    total_words.saturating_mul(281).div_ceil(128)
}

/// Word read from a RAM slice at a physical RAM offset (already masked
/// to the 2 MiB range). Used by the DMA-GPU paths to pull command
/// words without going through the full bus dispatch.
/// The write buffer's slots after the oldest `by` (at most four) left,
/// emptied slots zero.
#[inline(always)]
fn shift_write_queue(queue: [u64; 4], by: usize) -> [u64; 4] {
    match by {
        0 => queue,
        1 => [queue[1], queue[2], queue[3], 0],
        2 => [queue[2], queue[3], 0, 0],
        3 => [queue[3], 0, 0, 0],
        _ => [0; 4],
    }
}

fn read_ram_u32(ram: &[u8], phys: u32) -> u32 {
    let offset = (phys & crate::ram::MASK) as usize;
    if offset + 4 <= ram.len() {
        u32::from_le_bytes([
            ram[offset],
            ram[offset + 1],
            ram[offset + 2],
            ram[offset + 3],
        ])
    } else {
        0
    }
}

fn write_ram_u32(ram: &mut [u8], phys: u32, value: u32) {
    let offset = (phys & crate::ram::MASK) as usize;
    if offset + 4 <= ram.len() {
        ram[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
}

/// Halfword read from a RAM slice at a physical RAM offset. SPU DMA moves
/// halfwords: the BCR product counts 32-bit words, each feeding two samples,
/// and the completion delay is half that product.
fn read_ram_u16(ram: &[u8], phys: u32) -> u16 {
    let offset = (phys & crate::ram::MASK) as usize;
    if offset + 2 <= ram.len() {
        u16::from_le_bytes([ram[offset], ram[offset + 1]])
    } else {
        0
    }
}

fn write_ram_u16(ram: &mut [u8], phys: u32, value: u16) {
    let offset = (phys & crate::ram::MASK) as usize;
    if offset + 2 <= ram.len() {
        ram[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }
}

fn mdec_dma_word_count(block_control: u32, channel_control: u32) -> u32 {
    match (channel_control >> 9) & 0x3 {
        0 => block_control & 0xffff,
        1 => {
            let block_size = block_control & 0xffff;
            let block_count = (block_control >> 16).max(1) & 0xffff;
            block_size * block_count
        }
        _ => 0,
    }
}

fn zeroed_box<const N: usize>() -> Box<[u8; N]> {
    // Allocates a zero-initialised slice and converts it. The try_into
    // cannot fail because the source slice has exactly N elements.
    vec![0u8; N]
        .into_boxed_slice()
        .try_into()
        .expect("vec length matches const N")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `port1_pad_sample` reads back is what the setters wrote (the
    /// transcript of a pressed run is built from it).
    #[test]
    fn port1_pad_sample_reads_back_buttons_and_sticks() {
        let mut bus = Bus::new_without_bios();
        bus.attach_digital_pad_port1();
        bus.set_port1_buttons(crate::pad::ButtonState::from_bits(0x4008));
        bus.set_port1_sticks(1, 2, 3, 4);
        let s = bus.port1_pad_sample().expect("pad attached");
        assert_eq!(
            (s.buttons, s.right_x, s.right_y, s.left_x, s.left_y),
            (0x4008, 1, 2, 3, 4)
        );
    }
    use crate::irq::IrqSource;
    use crate::scheduler::EventSlot;

    fn synthetic_bios() -> Vec<u8> {
        // 512 KiB. First word is 0xDEADBEEF little-endian, then zeros.
        let mut bios = vec![0u8; memory::bios::SIZE];
        bios[0..4].copy_from_slice(&0xdead_beefu32.to_le_bytes());
        bios
    }

    #[test]
    fn console_watch_matches_a_line_start_only() {
        let mut bus = Bus::new_without_bios();
        bus.watch_debug_console(vec![b"gate: PASS".to_vec(), b"gate: FAIL".to_vec()]);
        let mut say = |bus: &mut Bus, text: &str| {
            for b in text.bytes() {
                bus.write8(0xbf80_2080, b);
            }
        };
        // Mentions the verdict mid-line, and a partial verdict line: no hit.
        say(&mut bus, "note: gate: PASS expected\n");
        say(&mut bus, "gate: PAS");
        assert_eq!(bus.console_watch_hit(), None);
        // The line only counts once it is complete (CR is ignored).
        say(&mut bus, "S\r");
        assert_eq!(bus.console_watch_hit(), None);
        say(&mut bus, "\n");
        assert_eq!(bus.console_watch_hit(), Some(&b"gate: PASS"[..]));
        // The first hit stays.
        say(&mut bus, "gate: FAIL (x)\n");
        assert_eq!(bus.console_watch_hit(), Some(&b"gate: PASS"[..]));
    }

    #[test]
    fn rejects_wrong_sized_bios() {
        assert!(matches!(
            Bus::new(vec![0u8; 1024]),
            Err(BusError::BiosSize { .. })
        ));
    }

    #[test]
    fn new_without_bios_exposes_retail_reset_vector_word() {
        let mut bus = Bus::new_without_bios();
        assert_eq!(bus.read32(0xbfc0_0000), 0x3c08_0013);
        assert_eq!(bus.read32(0xbfc0_0004), 0);
    }

    #[test]
    fn default_video_region_is_ntsc() {
        let bus = Bus::new(synthetic_bios()).unwrap();
        assert_eq!(bus.hsync_cycles(), HSYNC_CYCLES_NTSC);
        assert_eq!(bus.vblank_period(), VBLANK_PERIOD_CYCLES_NTSC);
    }

    #[test]
    fn set_pal_mode_switches_timings_and_reschedules_vblank() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.set_pal_mode();
        assert_eq!(bus.hsync_cycles(), HSYNC_CYCLES_PAL);
        assert_eq!(bus.vblank_period(), VBLANK_PERIOD_CYCLES_PAL);
        // VBlank slot should be armed for the PAL first-VBlank cycle.
        let target = bus
            .scheduler
            .target(crate::scheduler::EventSlot::VBlank)
            .expect("VBlank must be rescheduled on PAL switch");
        assert_eq!(target, FIRST_VBLANK_CYCLE_PAL);
    }

    #[test]
    fn gp1_display_mode_switches_video_region() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();

        bus.write32(crate::gpu::GP1_ADDR, 0x0800_0008);
        assert_eq!(bus.hsync_cycles(), HSYNC_CYCLES_PAL);
        assert_eq!(bus.vblank_period(), VBLANK_PERIOD_CYCLES_PAL);
        assert_eq!(
            bus.scheduler
                .target(crate::scheduler::EventSlot::VBlank)
                .unwrap(),
            FIRST_VBLANK_CYCLE_PAL,
        );

        bus.write32(crate::gpu::GP1_ADDR, 0x0800_0000);
        assert_eq!(bus.hsync_cycles(), HSYNC_CYCLES_NTSC);
        assert_eq!(bus.vblank_period(), VBLANK_PERIOD_CYCLES_NTSC);
        assert_eq!(
            bus.scheduler
                .target(crate::scheduler::EventSlot::VBlank)
                .unwrap(),
            FIRST_VBLANK_CYCLE_NTSC,
        );
    }

    #[test]
    fn gpu_irq_command_latches_and_acknowledges_i_stat() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();

        bus.write32(crate::gpu::GP0_ADDR, 0x1f00_0000);
        assert_eq!(bus.read32(crate::gpu::GP1_ADDR) & (1 << 24), 0);
        bus.add_cycles(crate::gpu::GP1_STATUS_LATCH_CYCLES as u32);
        assert_ne!(bus.read32(crate::gpu::GP1_ADDR) & (1 << 24), 0);
        assert_ne!(
            bus.read32(IRQ_STAT_ADDR) & (1 << (IrqSource::Gpu as u32)),
            0
        );

        bus.write32(crate::gpu::GP1_ADDR, 0x0200_0000);
        assert_ne!(bus.read32(crate::gpu::GP1_ADDR) & (1 << 24), 0);
        bus.add_cycles(crate::gpu::GP1_STATUS_LATCH_CYCLES as u32);
        assert_eq!(bus.read32(crate::gpu::GP1_ADDR) & (1 << 24), 0);
        assert_eq!(
            bus.read32(IRQ_STAT_ADDR) & (1 << (IrqSource::Gpu as u32)),
            0
        );
    }

    #[test]
    fn timer2_target_sticky_survives_lazy_bus_service() {
        const TIMER2_COUNTER: u32 = 0x1f80_1120;
        const TIMER2_MODE: u32 = 0x1f80_1124;
        const TIMER2_TARGET: u32 = 0x1f80_1128;
        const MODE_RESET_AT_TARGET: u32 = 1 << 3;
        const MODE_REACHED_TARGET: u32 = 1 << 11;

        let mut bus = Bus::new(synthetic_bios()).unwrap();

        bus.write32(TIMER2_TARGET, 32);
        bus.write32(TIMER2_COUNTER, 0);
        bus.write32(TIMER2_MODE, MODE_RESET_AT_TARGET);
        bus.tick(8192);

        let mode = bus.read32(TIMER2_MODE);
        let counter = bus.read32(TIMER2_COUNTER) & 0xffff;

        assert_ne!(mode & MODE_REACHED_TARGET, 0);
        assert!(
            counter < 32,
            "reset-at-target should wrap the counter below target, got {counter}"
        );
    }

    #[test]
    fn video_region_switch_preserves_scanline_phase() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        let phase = 500;
        bus.cycles = FIRST_VBLANK_CYCLE_NTSC + 100 * HSYNC_CYCLES_NTSC + phase;
        bus.scheduler.cancel(crate::scheduler::EventSlot::VBlank);
        bus.scheduler.schedule(
            crate::scheduler::EventSlot::VBlank,
            0,
            FIRST_VBLANK_CYCLE_NTSC + VBLANK_PERIOD_CYCLES_NTSC,
        );

        bus.write32(crate::gpu::GP1_ADDR, 0x0800_0008);

        let current_scanline = (VBLANK_START_SCANLINE_NTSC + 100) % HSYNC_TOTAL_NTSC;
        let remaining = VBLANK_START_SCANLINE_PAL - current_scanline;
        let expected = bus.cycles + remaining * HSYNC_CYCLES_NTSC - phase + 4;
        assert_eq!(
            bus.scheduler
                .target(crate::scheduler::EventSlot::VBlank)
                .unwrap(),
            expected,
        );
    }

    #[test]
    fn pal_to_ntsc_switch_wraps_scanlines_beyond_ntsc_frame() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.set_pal_mode();
        bus.cycles = FIRST_VBLANK_CYCLE_PAL + 280 * HSYNC_CYCLES_PAL + 500;
        bus.scheduler.cancel(crate::scheduler::EventSlot::VBlank);
        bus.scheduler.schedule(
            crate::scheduler::EventSlot::VBlank,
            0,
            FIRST_VBLANK_CYCLE_PAL + VBLANK_PERIOD_CYCLES_PAL,
        );

        bus.write32(crate::gpu::GP1_ADDR, 0x0800_0000);

        assert!(
            bus.scheduler
                .target(crate::scheduler::EventSlot::VBlank)
                .unwrap()
                > bus.cycles
        );
    }

    #[test]
    fn reads_first_bios_word_via_kseg1_reset_vector() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        assert_eq!(bus.read32(memory::bios::RESET_VECTOR), 0xdead_beef);
    }

    #[test]
    fn reads_first_bios_word_via_kseg0_and_kuseg() {
        // BIOS physical base mapped into KSEG0 (cached) and KUSEG.
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        assert_eq!(bus.read32(0x9fc0_0000), 0xdead_beef); // KSEG0
        assert_eq!(bus.read32(0x1fc0_0000), 0xdead_beef); // KUSEG physical alias
    }

    #[test]
    fn ram_starts_zeroed() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        assert_eq!(bus.read32(0x0000_0000), 0);
        assert_eq!(bus.read32(0x8000_0000), 0); // KSEG0 RAM
    }

    #[test]
    #[cfg(not(feature = "devkit-ram"))] // The 8 MiB board has no mirrors.
    fn ram_mirrors_wrap_within_8mib() {
        // Hardware mirrors the 2 MiB RAM four times up to 0x0080_0000.
        // A write to offset 0 should be visible at +2 MiB, +4 MiB, +6 MiB.
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.ram[0..4].copy_from_slice(&0x1122_3344u32.to_le_bytes());
        assert_eq!(bus.read32(0x0000_0000), 0x1122_3344);
        assert_eq!(bus.read32(0x0020_0000), 0x1122_3344);
        assert_eq!(bus.read32(0x0040_0000), 0x1122_3344);
        assert_eq!(bus.read32(0x0060_0000), 0x1122_3344);
    }

    #[test]
    fn segment_aliases_resolve_to_same_ram_word() {
        // One commercial title stashed a flag in a pointer's segment bits: the
        // C4-plant struct lived once in RAM, and the pointer was OR-ed with
        // 0x8000_0000 (KSEG0) or 0xA000_0000 (KSEG1) to encode wall vs
        // ground. All three segment views must resolve to the same word.
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.write32(0x8012_0000, 0xcafe_f00d); // write through KSEG0
        assert_eq!(bus.read32(0x0012_0000), 0xcafe_f00d); // KUSEG
        assert_eq!(bus.read32(0x8012_0000), 0xcafe_f00d); // KSEG0
        assert_eq!(bus.read32(0xa012_0000), 0xcafe_f00d); // KSEG1
    }

    #[test]
    fn scratchpad_is_unreachable_through_kseg1() {
        // Scratchpad is the D-cache used as fast RAM: cached segments only.
        // A KSEG1 (uncached) view bypasses the cache, so it must not reach
        // the scratchpad -- reads see open bus, writes are dropped.
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.write32(0x1f80_0010, 0x1234_5678); // KUSEG scratchpad
        assert_eq!(bus.read32(0x1f80_0010), 0x1234_5678); // KUSEG sees it
        assert_eq!(bus.read32(0x9f80_0010), 0x1234_5678); // KSEG0 sees it
        assert_eq!(bus.read32(0xbf80_0010), 0xffff_ffff); // KSEG1: unmapped
        bus.write32(0xbf80_0010, 0xdead_beef); // KSEG1 write dropped
        assert_eq!(bus.read32(0x1f80_0010), 0x1234_5678); // scratchpad intact
    }

    #[test]
    fn expansion_open_bus_reads_cover_every_access_width() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        for base in [memory::expansion2::BASE, memory::expansion3::BASE] {
            assert_eq!(bus.read8(base), 0xff);
            assert_eq!(bus.read16(base), 0xffff);
            assert_eq!(bus.read32(base), 0xffff_ffff);
        }
    }

    #[test]
    fn cpu_narrow_dma_stores_drive_the_complete_source_register() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.cpu_write8(Dma::BASE, 0x1234_5678);
        assert_eq!(bus.read32(Dma::BASE), 0x0034_5678);

        bus.cpu_write16(Dma::BASE + Dma::DPCR_OFFSET, 0x1234_5678);
        assert_eq!(bus.read32(Dma::BASE + Dma::DPCR_OFFSET), 0x1234_5678);
    }

    /// A byte or halfword store lands on the byte lanes its address selects:
    /// `sb` to DICR+2 writes bits 16..23 (the channel IRQ enables), with the
    /// rest of the register taken from the shifted source word. libcd's
    /// streaming reader enables the DMA3 IRQ exactly this way on the last
    /// sector of each movie frame; landing the byte in bits 0..7 instead
    /// meant the completion IRQ never fired and no frame was ever handed to
    /// the MDEC (Tekken 3, Spider-Man intros).
    #[test]
    fn cpu_narrow_dma_stores_land_on_the_addressed_byte_lanes() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        let dicr = Dma::BASE + Dma::DICR_OFFSET;
        bus.cpu_write8(dicr + 2, 0x0000_0088);
        assert_eq!(bus.read32(dicr) & 0x00ff_00ff, 0x0088_0000);

        bus.cpu_write16(Dma::BASE + Dma::DPCR_OFFSET + 2, 0x0000_1234);
        assert_eq!(bus.read32(Dma::BASE + Dma::DPCR_OFFSET), 0x1234_0000);
    }

    /// The other on-die 32-bit registers latch the complete data bus like
    /// DMA does (silicon: `cpu/io-access-bitwidth` reads the whole source
    /// word back from I_MASK and T0_TARGET after an aligned `sb`), so a
    /// store to byte 1..3 of one of them lands shifted onto its lanes.
    /// Before, the timers took the unshifted word, the
    /// interrupt controller ignored the store entirely, GPU and MDEC took
    /// the unshifted word, and memory control kept only the addressed byte.
    #[test]
    fn cpu_narrow_on_die_stores_land_on_the_addressed_byte_lanes() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();

        // T0_TARGET + 1.
        bus.cpu_write8(Timers::BASE + 0x9, 0x0000_0012);
        assert_eq!(bus.read16(Timers::BASE + 0x8), 0x1200);

        // I_MASK + 1 sets IRQ 8..10 enables.
        bus.cpu_write8(IRQ_MASK_ADDR + 1, 0x0000_0005);
        assert_eq!(bus.irq.mask(), 0x0500);

        // I_STAT + 1: the zero low lanes acknowledge IRQ 0..7 too.
        bus.irq.raise(IrqSource::VBlank);
        bus.irq.raise(IrqSource::Sio);
        bus.cpu_write8(IRQ_STAT_ADDR + 1, 0x0000_00ff);
        assert_eq!(bus.irq.stat(), 1 << 8);

        // GP1 + 3 = 03h: display enable, not GP1(00h) reset.
        assert_ne!(bus.read32(crate::gpu::GP1_ADDR) & (1 << 23), 0);
        bus.cpu_write8(crate::gpu::GP1_ADDR + 3, 0x0000_0003);
        assert_eq!(bus.read32(crate::gpu::GP1_ADDR) & (1 << 23), 0);

        // MDEC1 + 3 = 60h: enable both DMA requests.
        bus.cpu_write8(crate::mdec::MDEC_CTRL_STAT + 3, 0x0000_0060);
        assert!(bus.mdec.dma_in_enabled());
        assert!(bus.mdec.dma_out_enabled());

        // COM_DELAY + 1 replaces the whole register with the shifted word.
        let com_delay = 0x1f80_1020;
        bus.write32(com_delay, 0x0000_1325);
        bus.cpu_write8(com_delay + 1, 0x0000_0022);
        assert_eq!(bus.read32(com_delay), 0x0000_2200);
        // An aligned byte store drives the full source word.
        bus.cpu_write8(com_delay, 0x0003_1125);
        assert_eq!(bus.read32(com_delay), 0x0003_1125);
    }

    /// The SPU and the two serial ports sit on a 16-bit bus. A byte store
    /// to an odd address is shifted onto the high byte lane of its
    /// halfword, except on the SPU, which ignores it
    /// (psx-spx "SPU Bus-Width": 8-bit writes to odd addresses are ignored,
    /// even ones act as 16-bit writes of the low source halfword).
    #[test]
    fn cpu_narrow_halfword_bus_stores_land_on_the_addressed_byte_lane() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();

        // SIO0 baud + 1, SIO1 control + 1.
        bus.cpu_write8(Sio0::BASE + 0xf, 0x0000_0001);
        assert_eq!(bus.read16(Sio0::BASE + 0xe), 0x0100);
        bus.cpu_write8(Sio1::BASE + 0xb, 0x0000_0005);
        assert_eq!(bus.sio1.read32(Sio1::BASE + 0xa), 0x0500);

        // SPU voice 0 ADSR low: even byte store writes the low halfword,
        // odd byte store is dropped.
        let adsr = Spu::BASE + 0x08;
        bus.cpu_write8(adsr, 0x1234_5678);
        assert_eq!(bus.read16(adsr), 0x5678);
        bus.cpu_write8(adsr + 1, 0x0000_00ab);
        assert_eq!(bus.read16(adsr), 0x5678);
    }

    /// SIO1's registers are halfwords at +8, +A and +E. A narrow read of the
    /// upper halfword of a word (CTRL, BAUD) used to shift the aligned word's
    /// register instead, so `lhu SIO1_BAUD` always read 0 and WipEout's SIO1
    /// setup divided by it (BREAK 7 at VBlank ~935, with or without a BIOS).
    #[test]
    fn narrow_sio1_reads_select_the_addressed_halfword_register() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.cpu_write16(Sio1::BASE + 0xe, 0x0000_1234);
        bus.cpu_write16(Sio1::BASE + 0xa, 0x0000_0300);
        assert_eq!(bus.read16(Sio1::BASE + 0xe), 0x1234);
        assert_eq!(bus.read8(Sio1::BASE + 0xe), 0x34);
        assert_eq!(bus.read8(Sio1::BASE + 0xf), 0x12);
        assert_eq!(bus.read16(Sio1::BASE + 0xa), 0x0300);
        assert_eq!(bus.read8(Sio1::BASE + 0xb), 0x03);
    }

    /// Byte and halfword loads from the upper lanes of I_STAT / I_MASK read
    /// the register shifted down, instead of the I/O echo buffer.
    #[test]
    fn narrow_irq_reads_select_the_addressed_byte_lanes() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.cpu_write16(IRQ_MASK_ADDR, 0x0000_0501);
        bus.irq.raise(IrqSource::Sio);
        assert_eq!(bus.read8(IRQ_MASK_ADDR + 1), 0x05);
        assert_eq!(bus.read16(IRQ_MASK_ADDR + 2), 0);
        assert_eq!(bus.read8(IRQ_STAT_ADDR + 1), 0x01);
    }

    #[test]
    fn native_width_bridges_shape_narrow_mmio_accesses() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();

        bus.cpu_write8(Sio0::BASE + 0x8, 0x1234_5678);
        assert_eq!(bus.read32(Sio0::BASE + 0x8), 0x38);
        assert_eq!(bus.read8(Sio0::BASE + 0x8), 0x38);

        bus.cpu_write8(Sio1::BASE + 0x8, 0x1234_5678);
        assert_eq!(bus.read32(Sio1::BASE + 0x8), 0x78);

        bus.cpu_write8(crate::spu::SPUCNT, 0x1234_5678);
        assert_eq!(bus.read16(crate::spu::SPUCNT), 0x5678);

        assert_eq!(bus.read16(crate::cdrom::BASE), 0x1818);
        assert_eq!(bus.read32(crate::cdrom::BASE), 0x1818_1818);
        bus.cpu_write16(crate::cdrom::BASE, 0x1234_5678);
        assert_eq!(bus.read16(crate::cdrom::BASE), 0x1a1a);
        assert_eq!(bus.read32(crate::mdec::MDEC_CTRL_STAT), 0x8004_0000);
        assert_eq!(bus.read16(crate::mdec::MDEC_CTRL_STAT), 0);
        assert_eq!(bus.read8(crate::mdec::MDEC_CTRL_STAT), 0);
    }

    #[test]
    fn narrow_on_die_reads_retain_undriven_data_bus_lanes() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();

        bus.cpu_write8(IRQ_MASK_ADDR, 0x1234_5678);
        // Instruction-side traffic must not replace the data-side hold value.
        let _ = bus.read_instruction32(0);
        assert_eq!(bus.read32(IRQ_MASK_ADDR), 0x1234_0678);

        bus.cpu_write16(Timers::BASE + 8, 0x1234_5678);
        assert_eq!(bus.read32(Timers::BASE + 8), 0x1234_5678);
    }

    #[test]
    fn vblank_scheduler_fires_at_first_threshold() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        // Just below the first VBlank -- no fire yet.
        bus.tick(FIRST_VBLANK_CYCLE as u32 - 1);
        bus.run_vblank_scheduler();
        assert_eq!(bus.irq.stat() & 1, 0);

        // Cross the threshold -- one VBlank fires.
        bus.tick(2);
        bus.run_vblank_scheduler();
        assert_eq!(bus.irq.stat() & 1, 1);
        assert_eq!(
            bus.next_vblank_cycle(),
            FIRST_VBLANK_CYCLE + VBLANK_PERIOD_CYCLES
        );
    }

    #[test]
    fn gpustat_field_bit_reads_zero_through_the_vblank_and_returns_after_it() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.tick(FIRST_VBLANK_CYCLE as u32);
        // The second VBlank flips the flag to 1.
        bus.tick(VBLANK_PERIOD_CYCLES as u32);
        assert_eq!(
            bus.read32(crate::gpu::GP1_ADDR) >> 31,
            0,
            "right behind the edge"
        );
        let blank = crate::timers::vblank_lines(VBLANK_PERIOD_CYCLES / HSYNC_CYCLES_NTSC)
            * HSYNC_CYCLES_NTSC;
        bus.tick(blank as u32 - 100);
        assert_eq!(
            bus.read32(crate::gpu::GP1_ADDR) >> 31,
            0,
            "late in the blank"
        );
        bus.tick(200);
        assert_eq!(bus.read32(crate::gpu::GP1_ADDR) >> 31, 1, "after the blank");
        // And 0 again behind the next edge.
        bus.tick((VBLANK_PERIOD_CYCLES - blank) as u32);
        assert_eq!(bus.read32(crate::gpu::GP1_ADDR) >> 31, 0, "next edge");
    }

    #[test]
    fn vblank_scheduler_fires_on_exact_threshold() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.tick(FIRST_VBLANK_CYCLE as u32);
        assert_eq!(bus.irq.stat() & 1, 1);
        assert_eq!(
            bus.next_vblank_cycle(),
            FIRST_VBLANK_CYCLE + VBLANK_PERIOD_CYCLES
        );
    }

    #[test]
    fn vblank_scheduler_catches_up_after_long_tick() {
        // Tick far past the first VBlank in one go -- the scheduler
        // must fire every VBlank that would have elapsed, not just one.
        // Ack each time so we can count.
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.tick((FIRST_VBLANK_CYCLE + 3 * VBLANK_PERIOD_CYCLES + 1) as u32);
        bus.run_vblank_scheduler();
        // irq.stat bit 0 is either 0 or 1 -- can't count from there.
        // Instead, check next_vblank_cycle advanced by 4 periods.
        let expected = FIRST_VBLANK_CYCLE + 4 * VBLANK_PERIOD_CYCLES;
        assert_eq!(bus.next_vblank_cycle(), expected);
        // VBlank bit should be set (at least one fire happened).
        assert_eq!(bus.irq.stat() & 1, 1);
    }

    #[test]
    fn vblank_source_index_is_0() {
        // Sanity: IrqSource::VBlank is bit 0 of I_STAT (PSX-SPX).
        assert_eq!(IrqSource::VBlank as u32, 0);
    }

    #[test]
    fn sio_irq_waits_for_branch_boundary_drain() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.sio0
            .attach_port1(crate::pad::PortDevice::empty().with_pad(crate::pad::DigitalPad::new()));
        bus.write16(Sio0::BASE + 0x0a, 0x1002); // JOYN_OUTPUT | ACK_IRQ_ENABLE
        bus.write16(Sio0::BASE + 0x0e, 0x0001); // a bit time is one cycle
        bus.write8(Sio0::BASE, 0x01);

        // The byte arrives after ten bit times; /ACK rises behind it.
        assert_eq!(bus.scheduler.target(EventSlot::Sio0), Some(10));
        bus.drain_scheduler_events_post_op();
        let ack = 10 + 309;
        bus.tick(ack as u32 - bus.cycles() as u32 + 1);
        assert_eq!(
            bus.irq.stat() & (1 << (IrqSource::Controller as u32)),
            0,
            "per-instruction BIAS ticks must not raise SIO IRQ early"
        );

        bus.drain_scheduler_events_post_op();
        assert_ne!(
            bus.irq.stat() & (1 << (IrqSource::Controller as u32)),
            0,
            "the SIO IRQ is raised from the branch-boundary drain"
        );
    }

    #[test]
    fn cdrom_dma_requires_ready_sector() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.cdrom.debug_seed_data_fifo(&[], false, false);
        bus.dma.dpcr = 1 << (3 * 4 + 3);
        bus.dma.channels[3].base = 0;
        bus.dma.channels[3].block_control = 1;
        bus.dma.channels[3].channel_control = 0x1100_0000;

        bus.run_dma_channel(3);
        assert_eq!(read_ram_u32(&bus.ram[..], 0), 0);
        assert_eq!(bus.dma.channels[3].channel_control & (1 << 24), 0);
        assert_eq!(bus.scheduler.target(EventSlot::CdDma), None);
    }

    #[test]
    fn cdrom_dma_drains_ready_sector_without_request_latch() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.cdrom.debug_seed_data_fifo(&[1, 2, 3, 4], true, false);
        bus.dma.dpcr = 1 << (3 * 4 + 3);
        bus.dma.channels[3].base = 0;
        bus.dma.channels[3].block_control = 1;
        bus.dma.channels[3].channel_control = 0x1100_0000;

        let before = bus.cycles();
        bus.run_dma_channel(3);

        assert_eq!(read_ram_u32(&bus.ram[..], 0), 0x0403_0201);
        // The CPU is held for the whole burst, and CHCR is idle after it.
        assert_eq!(bus.cycles() - before, Bus::cd_dma_clocks(1));
        assert_eq!(bus.dma.channels[3].channel_control, 0);
        assert_eq!(bus.scheduler.target(EventSlot::CdDma), None);
    }

    #[test]
    fn a_cd_sector_dma_holds_the_cpu_for_68_clocks_a_word() {
        // hwtest v2.1: 512 words keep the CPU waiting about 35,000 clocks.
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.cdrom.debug_seed_data_fifo(&vec![7u8; 2048], true, true);
        bus.dma.dpcr = 1 << (3 * 4 + 3);
        bus.dma.channels[3].base = 0;
        bus.dma.channels[3].block_control = 512;
        bus.dma.channels[3].channel_control = 0x1100_0000;
        let before = bus.cycles();
        bus.run_dma_channel(3);
        let held = bus.cycles() - before;
        assert!((34_900..35_100).contains(&held), "held {held}");
        assert_eq!(bus.dma.channels[3].channel_control, 0);
    }

    #[test]
    fn dma_does_not_lose_byte_writes_to_dicr() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();

        bus.write8(0x1f80_10f6, 0x80);
        assert_eq!(bus.read8(0x1f80_10f6) & 0x08, 0);
        assert!(!bus.dma.notify_channel_done(3));

        bus.write8(0x1f80_10f6, 0x88);
        assert_ne!(bus.read8(0x1f80_10f6) & 0x08, 0);
        assert!(bus.dma.notify_channel_done(3));
    }

    #[test]
    fn cdrom_dma_zero_bcr_falls_back_to_buffered_sector_size() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.cdrom
            .debug_seed_data_fifo(&[1, 2, 3, 4, 5, 6, 7, 8], true, true);
        bus.dma.dpcr = 1 << (3 * 4 + 3);
        bus.dma.channels[3].base = 0;
        bus.dma.channels[3].block_control = 0;
        bus.dma.channels[3].channel_control = 0x1100_0000;

        assert_eq!(bus.run_dma_cdrom(), Some(2));
        assert_eq!(read_ram_u32(&bus.ram[..], 0), 0x0403_0201);
        assert_eq!(read_ram_u32(&bus.ram[..], 4), 0x0807_0605);
        assert_eq!(bus.cdrom.data_fifo_len(), 0);
        assert!(!bus.cdrom.data_transfer_armed());
    }

    #[test]
    fn cdrom_burst_dma_completes_after_a_quarter_of_its_words() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.cycles = 100;
        bus.cdrom
            .debug_seed_data_fifo(&[1, 2, 3, 4, 5, 6, 7, 8], true, true);
        bus.dma.dpcr = 1 << (3 * 4 + 3);
        bus.dma.channels[3].base = 0;
        bus.dma.channels[3].block_control = 2;
        bus.dma.channels[3].channel_control = 0x1140_0100;

        bus.run_dma_channel(3);

        assert_eq!(bus.scheduler.target(EventSlot::CdDma), Some(101));
    }

    /// Built on the word-count transport; the FIFO tests switch it on.
    fn linked_list_upload_fixture(guard: bool, split: bool, padding: usize) -> Bus {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.gpu.set_dma_fifo_model(false);
        bus.gpu_linked_list_fifo_guard = guard;
        bus.dma.dpcr = 1 << (2 * 4 + 3);
        bus.gpu.write32(crate::gpu::GP1_ADDR, 0x0400_0002);
        // Two complete 16x1 A0 uploads, each 11 payload words. A0 commands
        // in a linked list are legal; the diagnostic concerns node grouping.
        let mut first = vec![0xa000_0000, 0x0005_0004, 0x0001_0010];
        first.extend([0x1234_5678; 8]);
        let mut second = vec![0xa000_0000, 0x0006_0004, 0x0001_0010];
        second.extend([0xabcd_ef01; 8]);
        first.extend(std::iter::repeat_n(0, padding)); // GP0 NOPs
        let nodes = if split {
            vec![first, second]
        } else {
            first.extend(second);
            vec![first]
        };
        let mut addr = 0x300;
        for (index, words) in nodes.iter().enumerate() {
            let next = addr + 4 * (words.len() as u32 + 1);
            let link = if index + 1 == nodes.len() {
                0x00ff_ffff
            } else {
                next
            };
            write_ram_u32(&mut bus.ram[..], addr, ((words.len() as u32) << 24) | link);
            for (i, word) in words.iter().enumerate() {
                write_ram_u32(&mut bus.ram[..], addr + 4 + i as u32 * 4, *word);
            }
            addr = next;
        }
        bus.dma.channels[2].base = 0x300;
        bus.dma.channels[2].channel_control = 0x0100_0401;
        bus
    }

    /// A bus with the GPU DMA channel kicked on `nodes` empty packets (the
    /// header word is only the link), as hwtest records 0x33/0x34 and 0xFE do.
    fn empty_list_walk(nodes: u32) -> Bus {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.dma.dpcr = 1 << (2 * 4 + 3);
        bus.gpu.write32(crate::gpu::GP1_ADDR, 0x0400_0002);
        for index in 0..nodes {
            let link = if index + 1 == nodes {
                0x00ff_ffff
            } else {
                0x1000 + (index + 1) * 4
            };
            write_ram_u32(&mut bus.ram[..], 0x1000 + index * 4, link);
        }
        bus.dma.channels[2].base = 0x1000;
        bus.dma.channels[2].channel_control = 0x0100_0401;
        bus.run_dma_channel(2);
        bus
    }

    /// Clocks until the channel's busy bit clears.
    fn clocks_until_dma_done(bus: &mut Bus) -> u64 {
        let start = bus.cycles();
        while bus.dma.channels[2].channel_control & (1 << 24) != 0 {
            assert!(bus.cycles() - start < 1_000_000, "walk did not finish");
            bus.tick(1);
        }
        bus.cycles() - start
    }

    #[test]
    fn an_empty_node_costs_about_ten_and_a_quarter_clocks() {
        // Silicon, hwtest records 0x33/0x34 (launch PAL console): 256 and
        // 1024 empty nodes in 2654 and 10509 clocks including the probe's own
        // kick and poll, a slope of 10.23 a node.
        let mut short = empty_list_walk(256);
        let mut long = empty_list_walk(1024);
        let short = clocks_until_dma_done(&mut short);
        let long = clocks_until_dma_done(&mut long);
        let slope = (long - short) as f64 / 768.0;
        assert!((10.1..10.4).contains(&slope), "slope {slope}");
    }

    #[test]
    fn main_ram_reads_wait_while_a_list_walk_is_moving() {
        // Silicon, hwtest record 0xFE: 64 RAM loads during a 512-node empty
        // walk cost 770 clocks against 513 idle; with three nops each, 774
        // against 579. About 12 clocks a load either way. The loads are
        // charged from the same entry point the CPU uses.
        for (padding, expected) in [(1u32, 770u64), (4, 774)] {
            let mut bus = empty_list_walk(512);
            bus.tick(20);
            assert!(bus.gpu_list_walk_is_moving());
            let start = bus.cycles();
            for _ in 0..64 {
                let stalls = bus.ram_read_stalls(0x8000_0200);
                bus.add_cycles(1 + stalls + padding);
            }
            let took = bus.cycles() - start;
            assert!(took.abs_diff(expected) < 40, "padding {padding}: {took}");
            clocks_until_dma_done(&mut bus);
            assert!(!bus.gpu_list_walk_is_moving());
        }
    }

    #[test]
    fn ram_stores_queue_behind_a_moving_list_walk() {
        // hwtest records 0x1E1 and 0x1E3: 64 stores take about 800 clocks
        // while the walk runs, against 141 with the channel idle.
        let mut bus = empty_list_walk(512);
        bus.tick(20);
        let start = bus.cycles();
        for _ in 0..64 {
            let wait = bus.ram_write_stalls(0x8000_0200);
            bus.add_cycles(wait + 1);
        }
        let took = bus.cycles() - start;
        assert!((740..860).contains(&took), "took {took}");
        clocks_until_dma_done(&mut bus);
        let start = bus.cycles();
        for _ in 0..64 {
            let wait = bus.ram_write_stalls(0x8000_0200);
            bus.add_cycles(wait + 1);
        }
        assert!(bus.cycles() - start < 300);
    }

    #[test]
    fn a_store_behind_a_code_fill_reaches_ram_after_the_fill() {
        // hwtest v2.1 record 0x1B8: the write buffer cannot drain while a
        // code fill owns the RAM bus, but the core is not held for it.
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.tick(100);
        let now = bus.cycles();
        bus.code_fill_busy_until = now + 8;
        let wait = bus.ram_write_stalls(0x8000_0200);
        assert!(wait < 8, "the store waited {wait} for the fill");
        assert!(bus.write_queue[0] >= now + 8 + Bus::WRITE_AFTER_FILL);
    }

    #[test]
    fn a_code_fill_waits_for_the_stores_already_buffered() {
        // The fill and the buffered writes share the RAM bus, and the writes
        // the buffer has accepted go first.
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.tick(100);
        for _ in 0..3 {
            let wait = bus.ram_write_stalls(0x8000_0200);
            bus.add_cycles(wait + 1);
        }
        let landing = bus.write_queue.into_iter().max().unwrap();
        assert!(landing > bus.cycles());
        let stall = bus.icache_fill_stalls(0x0001_0000, 4, 0, true);
        assert!(
            u64::from(stall) >= landing - bus.cycles(),
            "fill stall {stall}, last write lands in {}",
            landing - bus.cycles()
        );
    }

    #[test]
    fn main_ram_reads_wait_while_a_gpu_block_dma_streams() {
        // hwtest record 0x145: 19 clocks more a load behind a block transfer.
        let mut bus = kick_gpu_block_dma((16 << 16) | 16);
        let idle = Bus::new(synthetic_bios())
            .unwrap()
            .ram_read_stalls(0x8000_0200);
        let busy = bus.ram_read_stalls(0x8000_0200);
        assert!(busy >= idle + GPU_BLOCK_RAM_READ_WAIT, "{busy} vs {idle}");
        // A zero count runs away: the loads keep waiting a long time.
        let mut runaway = kick_gpu_block_dma(16);
        runaway.add_cycles(100_000);
        assert!(runaway.ram_read_stalls(0x8000_0200) >= idle + GPU_BLOCK_RAM_READ_WAIT);
    }

    #[test]
    fn experimental_fifo_polyline_requires_terminator_before_next_node() {
        let mut bus = linked_list_upload_fixture(false, true, 0);
        bus.gpu.enable_experimental_dma_fifo();
        // One admitted burst can contain the full polyline. A node boundary
        // before its terminator does not request another node on the reference.
        for word in [0x4800_00ff, 0, 0x0001_0001] {
            bus.gpu.gp0_push_dma(word);
            bus.gpu.decay_busy(100);
        }
        assert!(!bus.gpu.dma_fifo_requests_node());
        bus.gpu.gp0_push_dma(0x5000_5000);
        bus.gpu.decay_busy(100);
        assert!(bus.gpu.dma_fifo_requests_node());
    }

    #[test]
    fn fifo_save_state_taken_mid_walk_resumes_the_walk() {
        let mut live = experimental_draw_burst(true);
        live.run_dma_channel(2);
        live.tick(300);
        assert!(live.experimental_gpu_list.is_some());
        let snapshot = psoxide_settings::savestate::SaveStateV1::new(&live, "dma", 0)
            .to_bytes()
            .unwrap();
        let state: psoxide_settings::savestate::SaveStateV1<Bus> =
            psoxide_settings::savestate::SaveStateV1::from_bytes(&snapshot).unwrap();
        let mut restored = state.payload;
        assert!(restored.gpu.experimental_dma_fifo_enabled());
        assert!(restored.experimental_gpu_list.is_some());
        live.tick(50000);
        restored.tick(50000);
        assert_eq!(live.gpu.vram.words(), restored.gpu.vram.words());
        assert_eq!(
            live.dma.channels[2].channel_control,
            restored.dma.channels[2].channel_control
        );
        assert_eq!(live.dma.channels[2].channel_control & (1 << 24), 0);
    }

    #[test]
    fn bus_uses_the_fifo_dma_model_by_default() {
        if std::env::var("PSOXIDE_EXPERIMENTAL_DMA_FIFO").as_deref() == Ok("0") {
            return;
        }
        let bus = Bus::new(synthetic_bios()).unwrap();
        assert!(bus.gpu.experimental_dma_fifo_enabled());
        assert!(!crate::gpu::Gpu::new().experimental_dma_fifo_enabled());
    }

    #[test]
    fn experimental_fifo_transfer_is_independent_of_tick_chunking() {
        let mut batched = experimental_draw_burst(true);
        let mut stepped = experimental_draw_burst(true);
        batched.run_dma_channel(2);
        stepped.run_dma_channel(2);
        batched.tick(50000);
        for _ in 0..50000 {
            stepped.tick(1);
        }
        assert_eq!(batched.gpu.vram.words(), stepped.gpu.vram.words());
        assert_eq!(
            batched.gpu.gp0_opcode_histogram(),
            stepped.gpu.gp0_opcode_histogram()
        );
        assert_eq!(
            batched.gpu.experimental_dma_dropped_words(),
            stepped.gpu.experimental_dma_dropped_words()
        );
        assert_eq!(
            batched.dma.channels[2].channel_control,
            stepped.dma.channels[2].channel_control
        );
    }

    fn stalled_ram_dma_machine(
        opcode: u32,
        uncached: bool,
        refresh: bool,
        prefix: bool,
    ) -> (crate::Cpu, Bus) {
        let mut bus = Bus::new_without_bios();
        let mut cpu = crate::Cpu::new();
        // Optional nop; memory op gp, 0(sp); j start; nop. Warm the
        // instruction cache without DMA, then stop at the loop entry.
        let op = (opcode << 26) | (29 << 21) | (28 << 16);
        let program = if prefix {
            vec![0, op, 0x0800_4000, 0]
        } else {
            vec![op, 0x0800_4000, 0, 0]
        };
        let bytes: Vec<_> = program.iter().flat_map(|w| w.to_le_bytes()).collect();
        bus.load_exe_payload(0x8001_0000, &bytes);
        let addr = if uncached { 0xa000_0304 } else { 0x8000_0304 };
        cpu.seed_from_exe(0x8001_0000, 0xe100_0002, Some(addr));
        cpu.set_block_cache_enabled(true);
        for _ in 0..12 {
            cpu.step(&mut bus).unwrap();
        }
        assert_eq!(cpu.pc(), 0x8001_0000);
        bus.gpu.enable_experimental_dma_fifo();
        bus.gpu.write32(crate::gpu::GP1_ADDR, 0x0400_0002);
        bus.write32(0x300, 0x01ff_ffff);
        bus.write32(0x304, 0xe100_0001);
        bus.dma.dpcr = 1 << (2 * 4 + 3);
        bus.dma.channels[2].base = 0x300;
        bus.dma.channels[2].channel_control = 0x0100_0401;
        bus.run_dma_channel(2);
        bus.add_cycles(14 - u32::from(prefix));
        let now = bus.cycles;
        let issued = now + 1 + u64::from(prefix);
        if refresh {
            bus.write_queue = [0; 4];
            bus.ram_write_buffer_ready_cycle = 0;
            bus.dram_refresh_deadline = issued;
        } else {
            bus.write_queue = [issued + 3, issued + 5, issued + 7, issued + 9];
            bus.ram_write_buffer_ready_cycle = issued + 9;
            bus.dram_refresh_deadline = u64::MAX;
        }
        assert!(issued < bus.quiet_limit());
        (cpu, bus)
    }

    #[test]
    fn cached_ram_store_waits_for_gpu_dma_fetch_before_overwriting_word() {
        for opcode in [0x28, 0x29, 0x2b] {
            for uncached in [false, true] {
                for refresh in [false, true] {
                    for prefix in [false, true] {
                        let make = || stalled_ram_dma_machine(opcode, uncached, refresh, prefix);
                        let (mut scalar, mut scalar_bus) = make();
                        let (mut cached, mut cached_bus) = make();
                        let steps = 1 + u64::from(prefix);
                        for _ in 0..steps {
                            scalar.step(&mut scalar_bus).unwrap();
                        }
                        let (ran, result) = cached.run(&mut cached_bus, steps, u64::MAX, |_| false);
                        result.unwrap();
                        assert_eq!(ran, steps);
                        assert!(cached.blocks_built() > 0);
                        assert_eq!(scalar_bus.cycles, cached_bus.cycles);
                        assert_eq!(scalar_bus.read32(0x304), 0xe100_0002);
                        assert_eq!(cached_bus.read32(0x304), 0xe100_0002);
                        // DMA consumes the old E1 command during the wait.
                        let mode = scalar_bus.gpu.read32(crate::gpu::GP1_ADDR).unwrap() & 0x1ff;
                        assert_eq!(mode, 1);
                        assert_eq!(
                            cached_bus.gpu.read32(crate::gpu::GP1_ADDR).unwrap() & 0x1ff,
                            mode
                        );
                        assert!(
                            postcard::to_allocvec(&cached_bus).unwrap()
                                == postcard::to_allocvec(&scalar_bus).unwrap()
                        );
                        assert!(
                            postcard::to_allocvec(&cached).unwrap()
                                == postcard::to_allocvec(&scalar).unwrap()
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn crossing_ram_store_after_streaming_fetch_is_not_fetched_twice() {
        for opcode in [0x28, 0x29, 0x2b] {
            for uncached in [false, true] {
                for refresh in [false, true] {
                    let make = || {
                        let (cpu, mut bus) =
                            stalled_ram_dma_machine(opcode, uncached, refresh, false);
                        let now = bus.cycles;
                        // The store's code word arrives in one cycle, before
                        // the next DMA fetch, but its data stall crosses it.
                        bus.experimental_gpu_list.as_mut().unwrap().setup_cycles = 3;
                        bus.gpu_quiet_until = 0;
                        bus.code_stream_active = true;
                        bus.code_fill_busy_until = now + 6;
                        bus.code_stream_next = 0x0001_0000;
                        bus.code_stream_end = 0x0001_0010;
                        bus.code_stream_next_ready = now + 1;
                        (cpu, bus)
                    };
                    let (mut scalar, mut scalar_bus) = make();
                    let (mut cached, mut cached_bus) = make();
                    scalar.step(&mut scalar_bus).unwrap();
                    let (ran, result) = cached.run(&mut cached_bus, 1, u64::MAX, |_| false);
                    result.unwrap();
                    assert_eq!(ran, 1);
                    assert!(cached.blocks_built() > 0);
                    assert_eq!(cached_bus.cycles, scalar_bus.cycles);
                    assert_eq!(
                        scalar_bus.gpu.read32(crate::gpu::GP1_ADDR).unwrap() & 0x1ff,
                        1
                    );
                    assert!(
                        postcard::to_allocvec(&cached_bus).unwrap()
                            == postcard::to_allocvec(&scalar_bus).unwrap()
                    );
                    assert!(
                        postcard::to_allocvec(&cached).unwrap()
                            == postcard::to_allocvec(&scalar).unwrap()
                    );
                }
            }
        }
    }

    #[test]
    fn direct_ram_store_waits_for_gpu_dma_fetch_before_overwriting_word() {
        for uncached in [false, true] {
            for refresh in [false, true] {
                let (_, mut direct) = stalled_ram_dma_machine(0x2b, uncached, refresh, false);
                let (_, mut scalar) = stalled_ram_dma_machine(0x2b, uncached, refresh, false);
                let addr = if uncached { 0xa000_0304 } else { 0x8000_0304 };
                direct.add_cycles(1);
                scalar.add_cycles(1);
                direct.cpu_ram_store32(addr, 0xe100_0002);
                scalar.cpu_write32(addr, 0xe100_0002);
                assert_eq!(scalar.gpu.read32(crate::gpu::GP1_ADDR).unwrap() & 0x1ff, 1);
                assert!(
                    postcard::to_allocvec(&direct).unwrap()
                        == postcard::to_allocvec(&scalar).unwrap()
                );
            }
        }
    }

    #[test]
    fn final_cached_ram_load_stall_can_cross_quiet_limit() {
        let (mut scalar, mut scalar_bus) = stalled_ram_dma_machine(0x23, false, false, false);
        let (mut cached, mut cached_bus) = stalled_ram_dma_machine(0x23, false, false, false);
        let limit = cached_bus.quiet_limit();
        scalar.step(&mut scalar_bus).unwrap();
        let (ran, result) = cached.run(&mut cached_bus, 1, u64::MAX, |_| false);
        result.unwrap();
        assert_eq!(ran, 1);
        assert!(cached_bus.cycles >= limit);
        assert!(
            postcard::to_allocvec(&cached_bus).unwrap()
                == postcard::to_allocvec(&scalar_bus).unwrap()
        );
        assert!(postcard::to_allocvec(&cached).unwrap() == postcard::to_allocvec(&scalar).unwrap());
    }

    #[test]
    fn gpu_list_pause_and_cancel_match_reference_cycles() {
        for before_pause in [1, 8, 16, 32, 80] {
            for cancel in [false, true] {
                let make = || {
                    let mut bus = experimental_draw_burst(true);
                    bus.run_dma_channel(2);
                    bus
                };
                let mut batched = make();
                let mut reference = make();
                let advance_batched = |bus: &mut Bus, cycles: u32| {
                    if cycles != 0 && bus.cycles + u64::from(cycles) < bus.quiet_limit() {
                        bus.advance_quiet(u64::from(cycles));
                    } else {
                        bus.add_cycles(cycles);
                    }
                };
                let advance_reference = |bus: &mut Bus, cycles: u32| {
                    for _ in 0..cycles {
                        bus.cycles = bus.cycles.wrapping_add(1);
                        bus.gpu.decay_busy(1);
                        bus.advance_experimental_gpu_list();
                    }
                };
                advance_batched(&mut batched, before_pause);
                advance_reference(&mut reference, before_pause);
                assert!(reference.experimental_gpu_list.is_some());
                let register = if cancel {
                    Dma::BASE + 2 * 0x10 + 8
                } else {
                    Dma::BASE + Dma::DPCR_OFFSET
                };
                batched.write32(register, 0);
                reference.write32(register, 0);
                // Real MMIO writes invalidate the cached quiet window. Both
                // recomputing that window and reusing it must preserve a paused
                // setup countdown; clearing CHCR must instead cancel the walk.
                for cycles in [0, 1, 2, 7, 32, 1024] {
                    advance_batched(&mut batched, cycles);
                    advance_reference(&mut reference, cycles);
                    assert!(
                        postcard::to_allocvec(&batched).unwrap()
                            == postcard::to_allocvec(&reference).unwrap(),
                        "pause at {before_pause}, cancel {cancel}, batch {cycles}, cycle {}: setup {:?} vs {:?}",
                        reference.cycles,
                        batched.experimental_gpu_list.as_ref().map(|l| l.setup_cycles),
                        reference.experimental_gpu_list.as_ref().map(|l| l.setup_cycles)
                    );
                }
                if !cancel {
                    batched.write32(Dma::BASE + Dma::DPCR_OFFSET, 1 << (2 * 4 + 3));
                    reference.write32(Dma::BASE + Dma::DPCR_OFFSET, 1 << (2 * 4 + 3));
                    for cycles in [0, 1, 7, 16, 64, 50000] {
                        advance_batched(&mut batched, cycles);
                        advance_reference(&mut reference, cycles);
                        assert!(
                            postcard::to_allocvec(&batched).unwrap()
                                == postcard::to_allocvec(&reference).unwrap(),
                            "resumed after {before_pause}, batch {cycles}, cycle {}",
                            reference.cycles
                        );
                    }
                }
            }
        }
    }

    /// The bus clock's batches and caches must leave exactly the state the
    /// plain per-cycle loop leaves, whatever the step size: the walk's
    /// payload pushes, its waits on a busy GPU, the known-not-quiet marker and
    /// the walk-moving flag the RAM accesses ask for.
    #[test]
    fn gpu_list_walk_matches_the_per_cycle_reference_for_any_step() {
        for split in [false, true] {
            for step in [1u32, 2, 3, 5, 8, 13, 64] {
                let make = || {
                    let mut bus = experimental_draw_burst(split);
                    bus.run_dma_channel(2);
                    bus
                };
                let mut batched = make();
                let mut reference = make();
                let mut total = 0u64;
                while total < 6_000 {
                    // Ask the way the CPU does: a RAM access, then the clock.
                    let moving = batched.gpu_list_walk_is_moving();
                    let list = reference.experimental_gpu_list.as_ref();
                    assert_eq!(
                        moving,
                        list.is_some_and(|l| reference.gpu_list_walk_is_moving_slow(l)),
                        "split {split}, step {step}, cycle {total}: walk-moving flag"
                    );
                    batched.add_zero_cycles();
                    batched.add_cycles(step);
                    for _ in 0..step {
                        reference.cycles = reference.cycles.wrapping_add(1);
                        reference.gpu.decay_busy(1);
                        reference.advance_experimental_gpu_list();
                    }
                    let before = total;
                    total += u64::from(step);
                    let sample = |bus: &Bus| {
                        let list = bus.experimental_gpu_list.as_ref();
                        (
                            bus.cycles,
                            bus.gpu.credits(),
                            bus.gpu.dma_input_fifo_snapshot(),
                            bus.gpu.gp0_write_count(),
                            list.map(|l| (l.address, l.word, l.remaining, l.setup_cycles)),
                        )
                    };
                    assert!(
                        sample(&batched) == sample(&reference),
                        "split {split}, step {step}, cycle {total}"
                    );
                    // The whole machine, now and then (it is a megabyte).
                    if before / 1_000 != total / 1_000 || total >= 6_000 {
                        assert!(
                            postcard::to_allocvec(&batched).unwrap()
                                == postcard::to_allocvec(&reference).unwrap(),
                            "split {split}, step {step}, cycle {total}: whole state"
                        );
                    }
                }
            }
        }
    }

    /// The store queue before it was written as straight-line code over the
    /// four slots (slice moves instead): the behaviour `Bus::queue_store`
    /// must keep.
    fn queue_store_reference(
        queue: &mut [u64; 4],
        now: u64,
        code_fill_busy_until: u64,
    ) -> (u32, u64) {
        let mut len = queue.iter().take_while(|&&slot| slot != 0).count();
        let landed = queue[..len].iter().take_while(|&&slot| slot <= now).count();
        if landed != 0 {
            queue.copy_within(landed..len, 0);
            len -= landed;
            queue[len..].fill(0);
        }
        let mut wait = 0;
        if len == queue.len() {
            wait = queue[0] - now;
            queue.copy_within(1.., 0);
            len -= 1;
            queue[len] = 0;
        }
        let issued = now + wait;
        let newest = if len == 0 { 0 } else { queue[len - 1] };
        let mut completion =
            (issued + Bus::WRITE_QUEUE_FIRST).max(newest + Bus::WRITE_QUEUE_PERIOD);
        if code_fill_busy_until > issued {
            completion = completion.max(code_fill_busy_until + Bus::WRITE_AFTER_FILL);
        }
        queue[len] = completion;
        (wait as u32, completion)
    }

    #[test]
    fn queue_store_matches_the_slice_version_on_random_store_streams() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        let mut reference = [0u64; 4];
        bus.cycles = 1_000;
        for _ in 0..200_000 {
            // Bursts of stores a clock or two apart, now and then a long gap
            // that lets the whole queue land, now and then a code fill.
            bus.cycles += match next() % 16 {
                0 => 1 + next() % 40,
                1 => 20,
                n => n % 3,
            };
            bus.code_fill_busy_until = if next() % 5 == 0 {
                bus.cycles + next() % 30
            } else {
                0
            };
            let (wait, completion) =
                queue_store_reference(&mut reference, bus.cycles, bus.code_fill_busy_until);
            assert_eq!(bus.queue_store(), wait);
            assert_eq!(bus.write_queue, reference);
            assert_eq!(bus.ram_write_buffer_ready_cycle, completion);
            // The caller charges the wait.
            bus.cycles += u64::from(wait);
        }
    }

    #[test]
    fn experimental_fifo_observes_dpcr_and_dreq_between_nodes() {
        let mut bus = linked_list_upload_fixture(false, true, 0);
        bus.gpu.enable_experimental_dma_fifo();
        bus.run_dma_channel(2);
        bus.tick(1); // header admitted
                     // These direct device pokes bypass MMIO cache invalidation.
        bus.dma.dpcr = 0;
        bus.gpu_quiet_until = 0;
        bus.tick(1000);
        assert_eq!(bus.gpu.vram.get_pixel(4, 5), 0);
        bus.dma.dpcr = 1 << (2 * 4 + 3);
        bus.gpu.write32(crate::gpu::GP1_ADDR, 0x0400_0000);
        bus.gpu_quiet_until = 0;
        bus.tick(1000);
        assert_eq!(bus.gpu.vram.get_pixel(4, 5), 0x5678); // admitted node finishes
        assert_eq!(bus.gpu.vram.get_pixel(4, 6), 0); // next node waits
        bus.gpu.write32(crate::gpu::GP1_ADDR, 0x0400_0002);
        bus.gpu_quiet_until = 0;
        bus.tick(1000);
        assert_eq!(bus.gpu.vram.get_pixel(4, 6), 0xef01);
    }

    #[test]
    fn experimental_fifo_fetches_words_over_time_and_preserves_small_uploads() {
        let mut bus = linked_list_upload_fixture(false, true, 0);
        bus.gpu.enable_experimental_dma_fifo();
        bus.run_dma_channel(2);
        assert_eq!(bus.gpu.vram.get_pixel(4, 5), 0);
        bus.tick(5);
        assert_eq!(bus.gpu.vram.get_pixel(4, 5), 0);
        write_ram_u32(&mut bus.ram[..], 0x310, 0xcafe_beef);
        bus.tick(10000);
        assert_eq!(bus.gpu.vram.get_pixel(4, 5), 0xbeef);
        assert_eq!(bus.gpu.vram.get_pixel(4, 6), 0xef01);
        assert_eq!(bus.gpu.experimental_dma_dropped_words(), 0);
        assert_eq!(bus.dma.channels[2].channel_control & (1 << 24), 0);
    }

    fn experimental_draw_burst(split: bool) -> Bus {
        let mut bus = linked_list_upload_fixture(false, true, 0);
        bus.gpu.enable_experimental_dma_fifo();
        // A costly fill followed by 249 legal NOPs. The same 252 words
        // can overflow one admitted burst but fit across small-node requests.
        let mut words = vec![0x0200_00ff, 0, (128 << 16) | 128];
        words.extend([0; 249]);
        let mut address = 0x300;
        let chunks: Vec<_> = words.chunks(if split { 15 } else { 252 }).collect();
        for (i, chunk) in chunks.iter().enumerate() {
            let next = address + (chunk.len() as u32 + 1) * 4;
            let link = if i + 1 == chunks.len() {
                0x00ff_ffff
            } else {
                next
            };
            write_ram_u32(
                &mut bus.ram[..],
                address,
                ((chunk.len() as u32) << 24) | link,
            );
            for (j, word) in chunk.iter().enumerate() {
                write_ram_u32(&mut bus.ram[..], address + (j as u32 + 1) * 4, *word);
            }
            address = next;
        }
        bus
    }

    #[test]
    fn default_bus_has_no_limit_oracles() {
        let bus = Bus::new(synthetic_bios()).unwrap();
        assert!(!bus.limits.configured());
        assert!(!bus.limits.is_active());
    }

    fn gpu_oracle() -> crate::limits::LimitOracles {
        use crate::limits::{LimitOracles, RangeSet, GPU};
        LimitOracles::new(
            GPU,
            0,
            RangeSet::default(),
            RangeSet::default(),
            RangeSet::default(),
        )
    }

    #[test]
    fn gpu_oracle_walks_a_drawing_list_at_once_with_the_same_pixels() {
        let mut timed = experimental_draw_burst(true);
        timed.run_dma_channel(2);
        timed.tick(64);
        assert_ne!(timed.dma.channels[2].channel_control & (1 << 24), 0);
        timed.tick(200_000);

        let mut free = experimental_draw_burst(true);
        free.set_limit_oracles(gpu_oracle());
        free.run_dma_channel(2);
        free.tick(1);
        free.tick(1);
        free.drain_scheduler_events_post_op();
        assert_eq!(free.dma.channels[2].channel_control & (1 << 24), 0);
        assert!(!free.gpu.is_busy());
        assert_eq!(timed.gpu.vram.words(), free.gpu.vram.words());
    }

    #[test]
    fn gpu_oracle_charges_no_draw_time() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.set_limit_oracles(gpu_oracle());
        bus.gpu.charge_busy(10_000);
        assert!(!bus.gpu.is_busy());
    }

    #[test]
    fn limit_oracles_wait_for_their_start_poll() {
        use crate::limits::{LimitOracles, RangeSet, GPU};
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.set_limit_oracles(LimitOracles::new(
            GPU,
            5,
            RangeSet::default(),
            RangeSet::default(),
            RangeSet::default(),
        ));
        bus.drain_scheduler_events_post_op();
        assert!(!bus.limits.is_active());
        bus.gpu.charge_busy(10_000);
        assert!(bus.gpu.is_busy());
    }

    #[test]
    fn limit_oracles_wait_for_their_start_cycle() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        let mut limits = gpu_oracle();
        limits.set_start_cycle(1_000);
        bus.set_limit_oracles(limits);
        assert!(!bus.limits.is_active());
        bus.tick(1_000);
        bus.drain_scheduler_events_post_op();
        assert!(bus.limits.is_active());
    }

    #[test]
    fn experimental_fifo_overflow_depends_on_timed_consumption_not_node_size_alone() {
        let mut burst = experimental_draw_burst(false);
        burst.gpu_dma_overflow_drops = true;
        burst.run_dma_channel(2);
        burst.tick(50000);
        assert!(burst.gpu.experimental_dma_dropped_words() > 0);
        let mut split = experimental_draw_burst(true);
        split.run_dma_channel(2);
        split.tick(50000);
        assert_eq!(split.gpu.experimental_dma_dropped_words(), 0);
        assert_eq!(burst.gpu.vram.words(), split.gpu.vram.words());
        // A0 upload words are consumed without the drawing-budget gate.
        // This 22-word node exceeds 16 but fits without any loss: the model
        // must not simply truncate every oversized node.
        let mut uploads = linked_list_upload_fixture(false, false, 0);
        uploads.gpu.enable_experimental_dma_fifo();
        uploads.run_dma_channel(2);
        uploads.tick(10000);
        assert_eq!(uploads.gpu.experimental_dma_dropped_words(), 0);
        assert_eq!(uploads.gpu.vram.get_pixel(4, 6), 0xef01);
    }

    /// A DMA burst holds the bus, so the CPU's CHCR write that stops a list
    /// can only land between nodes. The walker must therefore finish a node it
    /// has already admitted: stopping inside it leaves half a packet in the
    /// GPU's FIFO, and the next words the CPU sends are absorbed into it.
    #[test]
    fn live_gpu_list_stop_distinguishes_direction_and_mode_changes() {
        let mut bus = linked_list_upload_fixture(false, true, 0);
        bus.gpu.enable_experimental_dma_fifo();
        bus.run_dma_channel(2);
        assert!(bus.reprograms_live_gpu_list(0));
        assert!(bus.reprograms_live_gpu_list(0x400));
        assert!(bus.reprograms_live_gpu_list(1));
        assert!(!bus.reprograms_live_gpu_list(0x401));
        assert!(!bus.reprograms_live_gpu_list(0x0100_0401));
        bus.write32(Dma::BASE + 0x28, 0x401);
        assert!(!bus.reprograms_live_gpu_list(0));
    }

    #[test]
    fn stopping_a_list_finishes_the_admitted_node() {
        let mut bus = linked_list_upload_fixture(false, true, 0);
        bus.gpu.enable_experimental_dma_fifo();
        bus.run_dma_channel(2);
        let mut ticks = 0;
        // Walk until the first node is admitted and partly delivered.
        while bus
            .experimental_gpu_list
            .as_ref()
            .is_none_or(|l| l.need_header || l.remaining == 0 || l.remaining > 6)
        {
            bus.tick(1);
            ticks += 1;
            assert!(ticks < 200, "list never reached the middle of a node");
        }
        let stop = Dma::BASE + 2 * 0x10 + 8;
        bus.write32(stop, 0x0000_0401);
        bus.tick(10_000);
        // The whole first upload arrived: its last pixel is the second half
        // of the last payload word.
        assert_eq!(bus.gpu.vram.get_pixel(4, 5), 0x5678);
        assert_eq!(bus.gpu.vram.get_pixel(19, 5), 0x1234);
        assert_eq!(bus.dma.channels[2].channel_control & (1 << 24), 0);
    }

    /// A block-mode DMA carrying an A0h upload behind busy drawing must
    /// deliver every pixel: the channel waits on the GPU's request line, it
    /// does not lose the words that arrive while the input FIFO is full.
    #[test]
    fn block_dma_upload_behind_busy_gpu_loses_no_words() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.gpu.enable_experimental_dma_fifo();
        bus.dma.dpcr = 1 << (2 * 4 + 3);
        bus.gpu.write32(crate::gpu::GP1_ADDR, 0x0400_0002);
        bus.gpu.charge_busy(100_000);
        // 64x1 upload at (4, 5): 3 header words and 32 packed pixel words.
        let mut words = vec![0xa000_0000, 0x0005_0004, 0x0001_0040];
        words.extend((0..32u32).map(|i| ((2 * i + 1) << 16) | (2 * i)));
        for (i, word) in words.iter().enumerate() {
            write_ram_u32(&mut bus.ram[..], 0x300 + 4 * i as u32, *word);
        }
        bus.dma.channels[2].base = 0x300;
        bus.dma.channels[2].block_control = (5 << 16) | 7; // 5 blocks of 7 words
        bus.dma.channels[2].channel_control = 0x0100_0201;
        bus.run_dma_channel(2);
        bus.tick(100_000);
        assert_eq!(bus.gpu.experimental_dma_dropped_words(), 0);
        for x in 0..64u16 {
            assert_eq!(bus.gpu.vram.get_pixel(4 + x, 5), x, "pixel {x}");
        }
    }

    /// The channel waits for the drawing it queued behind: a block of more
    /// words than the FIFO holds ends when the GPU has taken the head
    /// command, not after the time the words take to move (hwtest v2.4,
    /// records 0x868 to 0x873). Software polling CHCR sees it busy until then.
    #[test]
    fn block_dma_behind_busy_gpu_ends_with_the_drawing() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.gpu.enable_experimental_dma_fifo();
        bus.dma.dpcr = 1 << (2 * 4 + 3);
        bus.gpu.write32(crate::gpu::GP1_ADDR, 0x0400_0002);
        bus.gpu.charge_busy(100_000);
        let mut words = vec![0xa000_0000, 0x0005_0004, 0x0001_0040];
        words.extend((0..32u32).map(|i| ((2 * i + 1) << 16) | (2 * i)));
        for (i, word) in words.iter().enumerate() {
            write_ram_u32(&mut bus.ram[..], 0x300 + 4 * i as u32, *word);
        }
        bus.dma.channels[2].base = 0x300;
        bus.dma.channels[2].block_control = (5 << 16) | 7;
        bus.dma.channels[2].channel_control = 0x0100_0201;
        bus.run_dma_channel(2);
        bus.tick(99_000);
        assert_ne!(
            bus.dma.channels[2].channel_control & (1 << 24),
            0,
            "still busy"
        );
        bus.tick(2_000);
        assert_eq!(bus.dma.channels[2].channel_control & (1 << 24), 0, "done");
        assert_eq!(bus.gpu.experimental_dma_dropped_words(), 0);
        for x in 0..64u16 {
            assert_eq!(bus.gpu.vram.get_pixel(4 + x, 5), x, "pixel {x}");
        }
    }

    /// A block of NOPs behind busy drawing is not held up: they draw nothing
    /// and the GPU takes them at once (hwtest v2.1 and v2.2 rows 0x67 to
    /// 0x6A read 126 to 440 clocks on the console).
    #[test]
    fn block_dma_of_nops_behind_busy_gpu_does_not_wait() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.gpu.enable_experimental_dma_fifo();
        bus.dma.dpcr = 1 << (2 * 4 + 3);
        bus.gpu.write32(crate::gpu::GP1_ADDR, 0x0400_0002);
        bus.gpu.charge_busy(100_000);
        for i in 0..64u32 {
            write_ram_u32(&mut bus.ram[..], 0x300 + 4 * i, 0);
        }
        bus.dma.channels[2].base = 0x300;
        bus.dma.channels[2].block_control = (4 << 16) | 16;
        bus.dma.channels[2].channel_control = 0x0100_0201;
        bus.run_dma_channel(2);
        bus.tick(2_000);
        assert_eq!(bus.dma.channels[2].channel_control & (1 << 24), 0, "done");
    }

    /// The same for commands: twelve flat triangles, more than the input
    /// FIFO holds, sent as one block behind a busy GPU. The last one is
    /// somewhere the others are not, and has to be drawn.
    #[test]
    fn block_dma_commands_behind_busy_gpu_lose_no_words() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.gpu.enable_experimental_dma_fifo();
        bus.dma.dpcr = 1 << (2 * 4 + 3);
        bus.gpu.write32(crate::gpu::GP1_ADDR, 0x0400_0002);
        let mut words = vec![0xe300_0000, 0xe400_0000 | (511 << 10) | 1023];
        for k in 0..12u32 {
            let (x, y) = if k == 11 { (200, 100) } else { (10, 10) };
            words.extend([
                0x2000_00ff,
                (y << 16) | x,
                (y << 16) | (x + 30),
                ((y + 30) << 16) | x,
            ]);
        }
        bus.gpu.charge_busy(100_000);
        for (i, word) in words.iter().enumerate() {
            write_ram_u32(&mut bus.ram[..], 0x300 + 4 * i as u32, *word);
        }
        bus.dma.channels[2].base = 0x300;
        bus.dma.channels[2].block_control = (words.len() as u32) | (1 << 16); // one block
        bus.dma.channels[2].channel_control = 0x0100_0201;
        bus.run_dma_channel(2);
        bus.tick(1_000_000);
        assert_eq!(bus.gpu.experimental_dma_dropped_words(), 0);
        assert_ne!(bus.gpu.vram.get_pixel(205, 105), 0, "the last triangle");
        assert_ne!(bus.gpu.vram.get_pixel(12, 12), 0, "the first triangle");
    }

    /// hwtest v1.24's packed list: four 24-word nodes of Gouraud
    /// triangles, then GP0(1Fh). Silicon delivered the 1Fh (case 224).
    fn packed_gouraud_list(drops: bool) -> Bus {
        let mut bus = linked_list_upload_fixture(false, true, 0);
        bus.gpu.enable_experimental_dma_fifo();
        bus.gpu_dma_overflow_drops = drops;
        let xy = |x: u32, y: u32| (y << 16) | x;
        let mut nodes: Vec<Vec<u32>> = (0..4)
            .map(|_| {
                (0..4)
                    .flat_map(|_| {
                        [
                            0x3000_0040,
                            xy(0, 0),
                            0x4000,
                            xy(63, 0),
                            0x40_0000,
                            xy(0, 63),
                        ]
                    })
                    .collect()
            })
            .collect();
        nodes.push(vec![0x1f00_0000]);
        let mut address = 0x1000;
        for (i, words) in nodes.iter().enumerate() {
            let next = address + (words.len() as u32 + 1) * 4;
            let link = if i + 1 == nodes.len() {
                0x00ff_ffff
            } else {
                next
            };
            write_ram_u32(
                &mut bus.ram[..],
                address,
                ((words.len() as u32) << 24) | link,
            );
            for (j, word) in words.iter().enumerate() {
                write_ram_u32(&mut bus.ram[..], address + (j as u32 + 1) * 4, *word);
            }
            address = next;
        }
        bus.dma.channels[2].base = 0x1000;
        bus.run_dma_channel(2);
        bus.tick(200_000);
        bus
    }

    #[test]
    fn fifo_node_larger_than_the_fifo_waits_and_keeps_the_final_1f() {
        let mut bus = packed_gouraud_list(false);
        assert_eq!(bus.gpu.experimental_dma_dropped_words(), 0);
        assert_eq!(bus.gpu.gp0_opcode_histogram()[0x30], 16);
        assert_eq!(bus.dma.channels[2].channel_control & (1 << 24), 0);
        assert_ne!(bus.gpu.read32(crate::gpu::GP1_ADDR).unwrap() & (1 << 24), 0);
        // The opt-in dropping rule loses words and, with them, the 1Fh.
        let dropping = packed_gouraud_list(true);
        assert!(dropping.gpu.experimental_dma_dropped_words() > 0);
    }

    #[test]
    fn fifo_dma_request_returns_before_the_last_primitive_finishes() {
        // Two 128x128 Gouraud triangles in their own nodes, then GP0(1Fh).
        let mut bus = linked_list_upload_fixture(false, true, 0);
        bus.gpu.enable_experimental_dma_fifo();
        let xy = |x: u32, y: u32| (y << 16) | x;
        let tri = [
            0x3000_0040,
            xy(0, 0),
            0x4000,
            xy(127, 0),
            0x40_0000,
            xy(0, 127),
        ];
        let nodes = [&tri[..], &tri[..], &[0x1f00_0000][..]];
        let mut address = 0x1000;
        for (i, words) in nodes.iter().enumerate() {
            let next = address + (words.len() as u32 + 1) * 4;
            let link = if i + 1 == nodes.len() {
                0x00ff_ffff
            } else {
                next
            };
            write_ram_u32(
                &mut bus.ram[..],
                address,
                ((words.len() as u32) << 24) | link,
            );
            for (j, word) in words.iter().enumerate() {
                write_ram_u32(&mut bus.ram[..], address + (j as u32 + 1) * 4, *word);
            }
            address = next;
        }
        bus.dma.channels[2].base = 0x1000;
        bus.run_dma_channel(2);
        while bus.dma.channels[2].channel_control & (1 << 24) != 0 {
            bus.tick(1);
        }
        bus.tick(64);
        // hwtest v1.24: bit 28 is back with CHCR, bits 24 and 26 wait for
        // the drawing (cases 219-222).
        let stat = bus.gpu.read32(crate::gpu::GP1_ADDR).unwrap();
        assert_ne!(stat & (1 << 28), 0);
        assert_eq!(stat & (1 << 24), 0);
        assert_eq!(stat & (1 << 26), 0);
        bus.tick(20_000);
        let stat = bus.gpu.read32(crate::gpu::GP1_ADDR).unwrap();
        assert_ne!(stat & (1 << 24), 0);
        assert_ne!(stat & (1 << 26), 0);
    }

    /// GPUSTAT.24 or I_STAT.1 after the posted status latch has matured.
    fn gpu_irq_seen(bus: &mut Bus) -> bool {
        bus.tick(200_000);
        bus.read32(crate::gpu::GP1_ADDR) & (1 << 24) != 0
            || bus.read32(IRQ_STAT_ADDR) & (1 << (IrqSource::Gpu as u32)) != 0
    }

    /// Words whose top byte is 1Fh but which never start a command: a
    /// VRAM upload payload, the parameters of a triangle and a rectangle,
    /// and the vertices and colours of both polyline kinds. Each stream
    /// ends back in command position.
    fn gp0_data_words_with_1f_top_byte() -> Vec<u32> {
        vec![
            // A0h: 4x1 upload, two payload words.
            0xa000_0000,
            0x0010_0020,
            0x0001_0004,
            0x1f00_1f00,
            0x1fff_1f1f,
            // Monochrome triangle with 1Fh-topped vertices.
            0x2000_00ff,
            0x1f00_0010,
            0x1f10_0020,
            0x1f20_0010,
            // Variable monochrome rectangle.
            0x6000_00ff,
            0x1f00_0000,
            0x1f00_0001,
            // Monochrome polyline, then the terminator.
            0x4800_00ff,
            0x1f00_0000,
            0x1f10_0010,
            0x1f20_0020,
            0x5555_5555,
            // Gouraud polyline: 1Fh in a colour and a vertex word.
            0x5800_00ff,
            0x0000_0000,
            0x1f00_ff00,
            0x0010_0010,
            0x1f00_00ff,
            0x1f20_0020,
            0x5000_5000,
        ]
    }

    #[test]
    fn gp0_port_data_words_with_1f_top_byte_do_not_raise_irq1() {
        for fifo in [true, false] {
            let mut bus = Bus::new(synthetic_bios()).unwrap();
            bus.gpu.set_dma_fifo_model(fifo);
            for word in gp0_data_words_with_1f_top_byte() {
                bus.write32(crate::gpu::GP0_ADDR, word);
                bus.tick(64);
            }
            assert!(!gpu_irq_seen(&mut bus), "fifo={fifo}");
            assert_eq!(bus.gpu.vram.get_pixel(0x20, 0x10), 0x1f00);
            assert_eq!(bus.gpu.vram.get_pixel(0x23, 0x10), 0x1fff);
            // The parser is back in command position: a real GP0(1Fh) acts.
            bus.write32(crate::gpu::GP0_ADDR, 0x1f00_0000);
            assert!(gpu_irq_seen(&mut bus), "fifo={fifo}");
        }
    }

    #[test]
    fn gp0_port_words_queued_behind_busy_drawing_keep_their_position() {
        // A full-VRAM fill keeps the GPU busy, so the FIFO model holds the
        // following commands in its input queue: whether a 1Fh-topped word
        // is a command depends on the queued words ahead of it, not only on
        // the packet being assembled.
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.gpu.set_dma_fifo_model(true);
        for word in [0x0200_0000, 0, (511 << 16) | 1023] {
            bus.write32(crate::gpu::GP0_ADDR, word);
        }
        for word in [
            0x2000_00ff,
            0x1f00_0010,
            0x1f10_0020,
            0x1f20_0010,
            0xa000_0000,
            0x0010_0020,
            0x0001_0002,
            0x1f00_1f00,
        ] {
            bus.write32(crate::gpu::GP0_ADDR, word);
            bus.add_cycles(1);
        }
        assert!(!gpu_irq_seen(&mut bus));
        assert_eq!(bus.gpu.vram.get_pixel(0x21, 0x10), 0x1f00);
        bus.write32(crate::gpu::GP0_ADDR, 0x1f00_0000);
        assert!(gpu_irq_seen(&mut bus));
    }

    /// A linked list at 0x1000, one node per entry.
    fn gpu_list_bus(fifo: bool, nodes: &[Vec<u32>]) -> Bus {
        let mut bus = linked_list_upload_fixture(false, true, 0);
        bus.gpu.set_dma_fifo_model(fifo);
        let mut address = 0x1000;
        for (i, words) in nodes.iter().enumerate() {
            let next = address + (words.len() as u32 + 1) * 4;
            let link = if i + 1 == nodes.len() {
                0x00ff_ffff
            } else {
                next
            };
            write_ram_u32(
                &mut bus.ram[..],
                address,
                ((words.len() as u32) << 24) | link,
            );
            for (j, word) in words.iter().enumerate() {
                write_ram_u32(&mut bus.ram[..], address + (j as u32 + 1) * 4, *word);
            }
            address = next;
        }
        bus.dma.channels[2].base = 0x1000;
        bus
    }

    /// The same words as linked-list nodes, one command per node except
    /// the upload, whose payload continues in a second node. (The FIFO
    /// model, like the reference sequencer, admits no node while a
    /// polyline is open, so each polyline stays whole.)
    fn gp0_data_word_nodes() -> Vec<Vec<u32>> {
        let words = gp0_data_words_with_1f_top_byte();
        [0..4, 4..5, 5..9, 9..12, 12..17, 17..24]
            .into_iter()
            .map(|range| words[range].to_vec())
            .collect()
    }

    #[test]
    fn gp0_linked_list_data_words_with_1f_top_byte_do_not_raise_irq1() {
        for fifo in [true, false] {
            let mut bus = gpu_list_bus(fifo, &gp0_data_word_nodes());
            bus.run_dma_channel(2);
            assert!(!gpu_irq_seen(&mut bus), "fifo={fifo}");
            assert_eq!(bus.dma.channels[2].channel_control & (1 << 24), 0);
            assert_eq!(bus.gpu.vram.get_pixel(0x20, 0x10), 0x1f00);
            assert_eq!(bus.gpu.vram.get_pixel(0x23, 0x10), 0x1fff);
        }
    }

    #[test]
    fn gp0_linked_list_final_1f_command_raises_irq1() {
        for fifo in [true, false] {
            let mut nodes = gp0_data_word_nodes();
            nodes.push(vec![0x1f00_0000]);
            let mut bus = gpu_list_bus(fifo, &nodes);
            bus.run_dma_channel(2);
            assert!(gpu_irq_seen(&mut bus), "fifo={fifo}");
        }
    }

    #[test]
    fn gp0_block_dma_upload_payload_with_1f_top_byte_does_not_raise_irq1() {
        for fifo in [true, false] {
            let mut bus = linked_list_upload_fixture(false, true, 0);
            bus.gpu.set_dma_fifo_model(fifo);
            for word in [0xa000_0000, 0x0010_0020, 0x0001_0008] {
                bus.write32(crate::gpu::GP0_ADDR, word);
            }
            for i in 0..4u32 {
                write_ram_u32(&mut bus.ram[..], 0x2000 + i * 4, 0x1f00_1f00 | i);
            }
            bus.dma.channels[2].base = 0x2000;
            bus.dma.channels[2].block_control = (2 << 16) | 2;
            bus.dma.channels[2].channel_control = 0x0100_0201;
            bus.run_dma_channel(2);
            assert!(!gpu_irq_seen(&mut bus), "fifo={fifo}");
            assert_eq!(bus.gpu.vram.get_pixel(0x20, 0x10), 0x1f00);
            assert_eq!(bus.gpu.vram.get_pixel(0x27, 0x10), 0x1f00);
            assert_eq!(bus.gpu.vram.get_pixel(0x26, 0x10), 0x1f03);
            // Block DMA of a command stream: the 1Fh here is a command.
            write_ram_u32(&mut bus.ram[..], 0x2000, 0x1f00_0000);
            bus.dma.channels[2].base = 0x2000;
            bus.dma.channels[2].block_control = (1 << 16) | 1;
            bus.dma.channels[2].channel_control = 0x0100_0201;
            bus.run_dma_channel(2);
            assert!(gpu_irq_seen(&mut bus), "fifo={fifo}");
        }
    }

    #[test]
    fn gpu_linked_list_waits_for_dreq_then_fetches_current_ram_once() {
        let mut bus = linked_list_upload_fixture(false, true, 0);
        bus.gpu.write32(crate::gpu::GP1_ADDR, 0x0400_0000);
        bus.run_dma_channel(2);
        assert!(bus.gpu_dma_waiting_for_request);
        assert_eq!(bus.scheduler.target(EventSlot::GpuDma), None);
        assert_eq!(bus.gpu.vram.get_pixel(4, 5), 0);
        bus.tick(100);
        assert_eq!(bus.gpu.vram.get_pixel(4, 5), 0);
        // Change RAM after the blocked kick: resumption must fetch this value,
        // not a payload snapshotted before the device requested any data.
        write_ram_u32(&mut bus.ram[..], 0x310, 0xcafe_beef);
        bus.write32(crate::gpu::GP1_ADDR, 0x0400_0002);
        bus.tick(100);
        assert_eq!(bus.gpu.vram.get_pixel(4, 5), 0xbeef);
        assert!(!bus.gpu_dma_waiting_for_request);
        let completion = bus.scheduler.target(EventSlot::GpuDma).unwrap();
        let commands = bus.gpu.gp0_opcode_histogram();
        bus.tick(1);
        assert_eq!(bus.scheduler.target(EventSlot::GpuDma), Some(completion));
        assert_eq!(bus.gpu.gp0_opcode_histogram(), commands);
        bus.tick(10000);
        assert_eq!(bus.dma.channels[2].channel_control & (1 << 24), 0);
    }

    /// While a GPU DMA waits for its request the clock may advance in one
    /// go up to the quiet limit ([`Bus::quiet_limit`]); stepping on from
    /// there one cycle at a time must leave exactly what stepping the whole
    /// way leaves, the DMA starting at the same cycle. The request rises
    /// here when a posted GP1 direction write lands.
    #[test]
    fn a_waiting_gpu_dma_starts_at_the_same_cycle_whether_the_clock_jumps_or_steps() {
        let setup = || {
            let mut bus = linked_list_upload_fixture(false, true, 0);
            bus.gpu.write32(crate::gpu::GP1_ADDR, 0x0400_0000);
            bus.run_dma_channel(2);
            assert!(bus.gpu_dma_waiting_for_request);
            // A CPU write posts the direction change; it lands later.
            bus.write32(crate::gpu::GP1_ADDR, 0x0400_0002);
            bus
        };
        let digest = |bus: &Bus| postcard::to_allocvec(bus).expect("serialise");
        for total in [40u64, 400, 4000] {
            let mut stepped = setup();
            for _ in 0..total {
                stepped.tick(1);
            }
            let mut jumped = setup();
            let end = jumped.cycles() + total;
            while jumped.cycles() < end {
                let room = jumped.quiet_limit().saturating_sub(jumped.cycles());
                let left = end - jumped.cycles();
                if room > 1 {
                    // Strictly below the limit, as a batch does.
                    jumped.advance_quiet((room - 1).min(left));
                } else {
                    jumped.tick(1);
                }
            }
            assert_eq!(jumped.cycles(), stepped.cycles());
            assert_eq!(
                jumped.gpu.vram.get_pixel(4, 5),
                stepped.gpu.vram.get_pixel(4, 5),
                "total {total}"
            );
            assert_eq!(
                jumped.scheduler.target(EventSlot::GpuDma),
                stepped.scheduler.target(EventSlot::GpuDma),
                "total {total}"
            );
            assert!(digest(&jumped) == digest(&stepped), "total {total}");
        }
    }

    #[test]
    fn gpu_request_dma_cancellation_does_not_resume_on_later_dreq() {
        let mut bus = linked_list_upload_fixture(false, true, 0);
        bus.gpu.write32(crate::gpu::GP1_ADDR, 0x0400_0000);
        bus.run_dma_channel(2);
        bus.dma.channels[2].channel_control = 0;
        bus.gpu.write32(crate::gpu::GP1_ADDR, 0x0400_0002);
        bus.tick(100);
        assert_eq!(bus.gpu.vram.get_pixel(4, 5), 0);
        assert!(!bus.gpu_dma_waiting_for_request);
        assert_eq!(bus.scheduler.target(EventSlot::GpuDma), None);
    }

    #[test]
    fn gpu_request_dma_survives_dpcr_suspend_and_save_restore() {
        let mut bus = linked_list_upload_fixture(false, true, 0);
        bus.gpu.write32(crate::gpu::GP1_ADDR, 0x0400_0000);
        bus.run_dma_channel(2);
        bus.dma.dpcr = 0;
        bus.tick(100);
        let snapshot = psoxide_settings::savestate::SaveStateV1::new(&bus, "dma", 0)
            .to_bytes()
            .unwrap();
        let state: psoxide_settings::savestate::SaveStateV1<Bus> =
            psoxide_settings::savestate::SaveStateV1::from_bytes(&snapshot).unwrap();
        let mut restored = state.payload;
        restored.gpu.write32(crate::gpu::GP1_ADDR, 0x0400_0002);
        restored.tick(100);
        assert_eq!(restored.gpu.vram.get_pixel(4, 5), 0);
        restored.dma.dpcr = 1 << (2 * 4 + 3);
        restored.tick(100);
        assert_eq!(restored.gpu.vram.get_pixel(4, 5), 0x5678);
        let completion = restored.scheduler.target(EventSlot::GpuDma);
        let snapshot = psoxide_settings::savestate::SaveStateV1::new(&restored, "dma", 0)
            .to_bytes()
            .unwrap();
        let state: psoxide_settings::savestate::SaveStateV1<Bus> =
            psoxide_settings::savestate::SaveStateV1::from_bytes(&snapshot).unwrap();
        let mut in_flight = state.payload;
        let commands = in_flight.gpu.gp0_opcode_histogram();
        in_flight.tick(1);
        assert_eq!(in_flight.gpu.gp0_opcode_histogram(), commands);
        assert_eq!(in_flight.scheduler.target(EventSlot::GpuDma), completion);
    }

    #[test]
    fn gpu_manual_dma_remains_cpu_triggered_with_dreq_off() {
        let mut bus = linked_list_upload_fixture(false, false, 0);
        bus.gpu.write32(crate::gpu::GP1_ADDR, 0x0400_0000);
        bus.dma.channels[2].base = 0x304;
        bus.dma.channels[2].block_control = 11;
        bus.dma.channels[2].channel_control = 0x1100_0001;
        bus.run_dma_channel(2);
        assert_eq!(bus.gpu.vram.get_pixel(4, 5), 0x5678);
        assert!(!bus.gpu_dma_waiting_for_request);
    }

    #[test]
    fn gpu_linked_list_fifo_guard_accepts_uploads_and_sixteen_payload_words() {
        let mut bus = linked_list_upload_fixture(true, true, 5);
        assert!(bus.run_dma_gpu().is_some());
        assert_eq!(bus.gpu.vram.get_pixel(4, 5), 0x5678);
        assert_eq!(bus.gpu.vram.get_pixel(19, 5), 0x1234);
        assert_eq!(bus.gpu.vram.get_pixel(4, 6), 0xef01);
    }

    #[test]
    fn gpu_linked_list_fifo_guard_regrouping_preserves_the_command_stream() {
        let mut original = linked_list_upload_fixture(false, false, 0);
        let mut regrouped = linked_list_upload_fixture(true, true, 0);
        assert!(original.run_dma_gpu().is_some());
        assert!(regrouped.run_dma_gpu().is_some());
        assert_eq!(original.gpu.vram.words(), regrouped.gpu.vram.words());
        assert_eq!(
            original.gpu.gp0_opcode_histogram(),
            regrouped.gpu.gp0_opcode_histogram()
        );
    }

    #[test]
    fn gpu_linked_list_fifo_guard_rejects_celeste_sized_node_before_payload() {
        // Same 252-word size as the first unchanged Celeste active-frame
        // node. Valid commands alone do not make that grouping conformant.
        let mut bus = linked_list_upload_fixture(true, false, 230);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| bus.run_dma_gpu()));
        let error = result.expect_err("252-word node must fail the opt-in diagnostic");
        let message = error.downcast_ref::<String>().unwrap();
        assert!(message.contains("mode=linked-list"));
        assert!(message.contains("node=0x00000300"));
        assert!(message.contains("payload_words=252"));
        assert_eq!(bus.gpu.vram.get_pixel(4, 5), 0);
        assert_eq!(bus.gpu.vram.get_pixel(4, 6), 0);
    }

    #[test]
    fn gpu_block_dma_from_device_reads_gpuread_instead_of_pushing_gp0() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.gpu.write32(crate::gpu::GP1_ADDR, 0x0400_0003);
        bus.dma.dpcr = 1 << (2 * 4 + 3);
        bus.gpu.vram.set_pixel(4, 5, 0xcafe);
        bus.gpu.vram.set_pixel(5, 5, 0xbeef);

        bus.gpu.gp0_push(0xc0_00_00_00);
        bus.gpu.gp0_push(0x0005_0004);
        bus.gpu.gp0_push(0x0001_0002);
        let hist_before = bus.gpu.gp0_opcode_histogram();

        // If the DMA path ignores direction, this word is pushed to GP0
        // as a fill command. Correct direction reads GPUREAD into RAM.
        write_ram_u32(&mut bus.ram[..], 0x300, 0x0200_ff00);
        bus.dma.channels[2].base = 0x300;
        bus.dma.channels[2].block_control = (1 << 16) | 1;
        bus.dma.channels[2].channel_control = 0x0100_0200;

        assert_eq!(bus.run_dma_gpu(), Some(3));
        assert_eq!(read_ram_u32(&bus.ram[..], 0x300), 0xbeef_cafe);
        assert_eq!(bus.gpu.gp0_opcode_histogram(), hist_before);
    }

    #[test]
    fn gpu_upload_block_dma_uses_silicon_calibrated_request_pacing() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.gpu.write32(crate::gpu::GP1_ADDR, 0x0400_0002);
        bus.dma.dpcr = 1 << (2 * 4 + 3);
        bus.gpu.gp0_push(0xa000_0000);
        bus.gpu.gp0_push(0);
        bus.gpu.gp0_push((64 << 16) | 64); // 4096 pixels / 2 = 2048 words
        bus.dma.channels[2].base = 0x400;
        bus.dma.channels[2].block_control = (128 << 16) | 16;
        bus.dma.channels[2].channel_control = 0x0100_0201;

        // 2048 words + 10 cycles * 128 blocks + 250-cycle pipeline.
        assert_eq!(bus.run_dma_gpu(), Some(3578));
        assert!(!bus.gpu.vram_upload_active());
    }

    fn kick_gpu_block_dma(bcr: u32) -> Bus {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.gpu.write32(crate::gpu::GP1_ADDR, 0x0400_0002);
        bus.dma.dpcr = 1 << (2 * 4 + 3);
        bus.dma.channels[2].base = 0x1000;
        bus.dma.channels[2].block_control = bcr;
        bus.dma.channels[2].channel_control = 0x0100_0201;
        bus.run_dma_channel(2);
        bus
    }

    const GPU_MADR: u32 = 0x1f80_10a0;
    const GPU_BCR: u32 = 0x1f80_10a4;
    const GPU_CHCR: u32 = 0x1f80_10a8;

    #[test]
    fn a_block_dma_counts_its_blocks_down_in_bcr_and_advances_madr() {
        // hwtest v2.1: BCR's block count falls to zero as blocks finish.
        let mut bus = kick_gpu_block_dma((16 << 16) | 16);
        let whole = bus.scheduler.target(EventSlot::GpuDma).unwrap() - bus.cycles();
        bus.add_cycles((whole / 2) as u32);
        let count = bus.read32(GPU_BCR) >> 16;
        assert!((1..16).contains(&count), "count {count} mid-transfer");
        assert_eq!(bus.read32(GPU_BCR) & 0xffff, 16);
        assert!(bus.read32(GPU_MADR) > 0x1000);
        assert_ne!(bus.read32(GPU_CHCR) & (1 << 24), 0);

        bus.add_cycles(whole as u32);
        bus.drain_scheduler_events_post_op();
        assert_eq!(bus.read32(GPU_CHCR) & (1 << 24), 0);
        assert_eq!(bus.read32(GPU_BCR), 16);
        assert_eq!(bus.read32(GPU_MADR), 0x1000 + 16 * 16 * 4);
    }

    #[test]
    fn reprogramming_a_busy_block_channel_keeps_what_software_wrote() {
        // ps1-tests gpu/texture-overflow kicks a second upload while the
        // first still runs: its MADR and BCR writes must stick.
        let mut bus = kick_gpu_block_dma((1024 << 16) | 8);
        bus.add_cycles(500);
        bus.write32(GPU_MADR, 0x4000);
        bus.write32(GPU_BCR, (3 << 16) | 8);
        assert_eq!(bus.read32(GPU_MADR), 0x4000);
        assert_eq!(bus.read32(GPU_BCR), (3 << 16) | 8);
        bus.add_cycles(500);
        assert_eq!(bus.read32(GPU_MADR), 0x4000);
        assert_eq!(bus.read32(GPU_BCR), (3 << 16) | 8);
    }

    #[test]
    fn a_block_dma_kicked_with_a_zero_count_runs_65536_blocks() {
        // hwtest v2.1: re-kicking a finished block transfer without rewriting
        // BCR ran away on a console: the count wrapped below zero.
        let mut bus = kick_gpu_block_dma(16);
        assert_eq!(bus.read32(GPU_BCR) >> 16, 0);
        bus.add_cycles(2_000);
        bus.drain_scheduler_events_post_op();
        assert_ne!(bus.read32(GPU_CHCR) & (1 << 24), 0, "still running");
        let count = bus.read32(GPU_BCR) >> 16;
        assert!(count > 0xf000, "count {count:#x} counts down through zero");
        // Software stopping it freezes the registers where they are.
        bus.write32(GPU_CHCR, 0);
        let frozen = (bus.read32(GPU_MADR), bus.read32(GPU_BCR));
        bus.add_cycles(2_000);
        assert_eq!((bus.read32(GPU_MADR), bus.read32(GPU_BCR)), frozen);
    }

    #[test]
    fn gpu_download_dma_uses_silicon_calibrated_readback_pacing() {
        assert_eq!(gpu_download_cycles(38_400), 84_300);
    }

    #[test]
    fn architectural_gp0_store_stalls_behind_gpu_execution_backlog() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        let before = bus.cycles();
        bus.gpu.charge_busy(1_234);

        bus.cpu_write32(crate::gpu::GP0_ADDR, 0); // GP0 NOP

        assert_eq!(bus.cycles(), before + 1_234);
        assert!(!bus.gpu.is_busy());
    }

    #[test]
    fn gpu_manual_dma_moves_upload_data_without_trigger_bit() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.dma.dpcr = 1 << (2 * 4 + 3);
        bus.gpu.gp0_push(0xa000_0000);
        bus.gpu.gp0_push((5 << 16) | 4);
        bus.gpu.gp0_push((1 << 16) | 2);
        write_ram_u32(&mut bus.ram[..], 0x400, 0xbeef_cafe);
        bus.dma.channels[2].base = 0x400;
        bus.dma.channels[2].block_control = 1;
        bus.dma.channels[2].channel_control = 0x0100_0001;

        assert_eq!(bus.run_dma_gpu(), Some(124));
        assert_eq!(bus.gpu.vram.get_pixel(4, 5), 0xcafe);
        assert_eq!(bus.gpu.vram.get_pixel(5, 5), 0xbeef);
    }

    #[test]
    fn gpu_manual_chopping_cycles_include_dma_and_cpu_windows() {
        let chcr = (1 << 8) | (3 << 16) | (4 << 20); // DMA 8 words, CPU 16 clocks
        assert_eq!(gpu_upload_manual_cycles(2048, chcr), 7803);
    }

    #[test]
    fn spu_dma_transfers_two_halfwords_per_word_at_late_pal_cadence() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.cycles = crate::spu::SAMPLE_CYCLES;
        bus.spu.write16(crate::spu::TRANSFER_ADDR, 0);
        bus.spu.write16(crate::spu::SPUCNT, 2 << 4);
        bus.dma.dpcr = 1 << (4 * 4 + 3);

        // 64 distinct source halfwords -- a 32-word DMA must move ALL of
        // them (each 32-bit word is two SPU halfwords). The earlier bug
        // moved only 32, leaving the upper half of every sample bank zero.
        for i in 0..64u16 {
            write_ram_u16(&mut bus.ram[..], 0x100 + u32::from(i) * 2, 0x2000 + i);
        }

        // BCR = block_size 8 * block_count 4 = 32 words = 64 halfwords.
        bus.dma.channels[4].base = 0x100;
        bus.dma.channels[4].block_control = (4 << 16) | 8;
        bus.dma.channels[4].channel_control = 0x0100_0201;
        bus.run_dma_channel(4);

        // 64 halfwords at 32 clocks plus a 34-clock DRAM burst = 2082.
        assert_eq!(bus.scheduler.target(EventSlot::SpuDma), Some(2850));

        // All 64 halfwords landed in SPU RAM (the bug stopped at 32).
        bus.spu.write16(crate::spu::TRANSFER_ADDR, 0);
        let mut copied = [0u16; 64];
        bus.spu.dma_read(&mut copied);
        assert_eq!(copied[0], 0x2000);
        assert_eq!(copied[31], 0x201f);
        assert_eq!(copied[63], 0x203f);
    }

    #[test]
    fn early_spu_dma_write_accepts_only_the_first_32_bit_word() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.apply_scph_9902_profile();
        bus.spu.write16(crate::spu::TRANSFER_ADDR, 0);
        bus.spu.write16(crate::spu::SPUCNT, 2 << 4);
        bus.dma.dpcr = 1 << (4 * 4 + 3);
        for (i, value) in [0x1111, 0x2222, 0x3333, 0x4444].into_iter().enumerate() {
            write_ram_u16(&mut bus.ram[..], 0x100 + i as u32 * 2, value);
        }
        bus.dma.channels[4].base = 0x100;
        bus.dma.channels[4].block_control = (1 << 16) | 2;
        bus.dma.channels[4].channel_control = 0x0100_0201;

        assert!(bus.run_dma_spu().is_some());

        bus.spu.write16(crate::spu::TRANSFER_ADDR, 0);
        let mut copied = [0u16; 4];
        bus.spu.dma_read(&mut copied);
        assert_eq!(copied, [0x1111, 0x2222, 0, 0]);
    }

    #[test]
    fn default_profile_accepts_full_early_spu_dma_write() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.spu.write16(crate::spu::TRANSFER_ADDR, 0);
        bus.spu.write16(crate::spu::SPUCNT, 2 << 4);
        bus.dma.dpcr = 1 << (4 * 4 + 3);
        for (i, value) in [0x1111, 0x2222, 0x3333, 0x4444].into_iter().enumerate() {
            write_ram_u16(&mut bus.ram[..], 0x100 + i as u32 * 2, value);
        }
        bus.dma.channels[4].base = 0x100;
        bus.dma.channels[4].block_control = (1 << 16) | 2;
        bus.dma.channels[4].channel_control = 0x0100_0201;

        assert!(bus.run_dma_spu().is_some());

        bus.spu.write16(crate::spu::TRANSFER_ADDR, 0);
        let mut copied = [0u16; 4];
        bus.spu.dma_read(&mut copied);
        assert_eq!(copied, [0x1111, 0x2222, 0x3333, 0x4444]);
    }

    #[test]
    fn architectural_narrow_spu_stores_catch_up_elapsed_samples() {
        for width in [1, 2] {
            let mut bus = Bus::new_without_bios();
            bus.add_cycles(crate::spu::SAMPLE_CYCLES as u32);
            assert_eq!(bus.spu.samples_produced(), 0);
            if width == 1 {
                bus.cpu_write8(crate::spu::MAIN_VOL_L, 0x1234);
            } else {
                bus.cpu_write16(crate::spu::MAIN_VOL_L, 0x1234);
            }
            assert_eq!(bus.spu.samples_produced(), 1);
            assert_eq!(bus.read16(crate::spu::MAIN_VOL_L), 0x1234);
        }
    }

    #[test]
    fn spu_dma_irq_addr_match_raises_irq9_immediately() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.cycles = crate::spu::SAMPLE_CYCLES;
        bus.spu.write16(crate::spu::TRANSFER_ADDR, 0);
        bus.spu.write16(crate::spu::IRQ_ADDR, 0);
        bus.spu.write16(crate::spu::SPUCNT, (2 << 4) | (1 << 6));
        bus.dma.dpcr = 1 << (4 * 4 + 3);
        write_ram_u16(&mut bus.ram[..], 0x100, 0xcafe);

        bus.dma.channels[4].base = 0x100;
        bus.dma.channels[4].block_control = (1 << 16) | 1;
        bus.dma.channels[4].channel_control = 0x0100_0201;
        bus.run_dma_channel(4);

        assert_ne!(bus.irq.stat() & (1 << (IrqSource::Spu as u32)), 0);
    }

    #[test]
    fn decoded_buffer_spu_irq_reaches_i_stat() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.spu.write16(crate::spu::IRQ_ADDR, 0x0080); // 0x400 bytes
        bus.spu.write16(crate::spu::SPUCNT, 1 << 6);

        bus.run_spu_samples(1);

        assert_ne!(bus.irq.stat() & (1 << (IrqSource::Spu as u32)), 0);
    }

    #[test]
    fn spu_read_dma_writes_halfwords_back_to_ram() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        // Non-zero SPU delay bits make SPU->RAM DMA reads stable.
        bus.memory_control.write(
            0x1f80_1014,
            crate::bus::memory_timing::AccessWidth::Word,
            0x2209_31e1,
        );
        bus.spu.write16(crate::spu::TRANSFER_ADDR, 0);
        bus.spu.write16(crate::spu::SPUCNT, 3 << 4);
        bus.dma.dpcr = 1 << (4 * 4 + 3);
        let payload = [0x1111u16, 0x2222, 0x3333, 0x4444];
        bus.spu.dma_write(&payload);
        bus.spu.write16(crate::spu::TRANSFER_ADDR, 0);

        bus.dma.channels[4].base = 0x300;
        bus.dma.channels[4].block_control = (1 << 16) | 4;
        bus.dma.channels[4].channel_control = 0x0100_0200;

        assert_eq!(bus.run_dma_spu(), Some(261));
        assert_eq!(read_ram_u16(&bus.ram[..], 0x300), 0x1111);
        assert_eq!(read_ram_u16(&bus.ram[..], 0x302), 0x2222);
        assert_eq!(read_ram_u16(&bus.ram[..], 0x304), 0x3333);
        assert_eq!(read_ram_u16(&bus.ram[..], 0x306), 0x4444);
    }

    #[test]
    fn otc_completion_clears_trigger_and_busy_but_keeps_hardwired_step() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.dma.channels[6].channel_control = 0x1100_0002;
        assert!(!bus.complete_dma_channel(6));
        assert_eq!(bus.dma.channels[6].channel_control, 0x0000_0002);
    }

    #[test]
    fn otc_halts_cpu_for_dram_hyper_page_transfer() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.cycles = 100;
        bus.dma.dpcr = 1 << (6 * 4 + 3);
        bus.dma.channels[6].base = 0x400;
        bus.dma.channels[6].block_control = 16;
        bus.dma.channels[6].channel_control = 0x1100_0002;

        bus.run_dma_channel(6);

        // 16 data cycles + one DRAM row-address setup cycle.
        assert_eq!(bus.cycles, 117);
        assert_eq!(bus.scheduler.target(EventSlot::OtcDma), Some(119));
        assert_eq!(bus.dma.channels[6].channel_control, 0x1100_0002);

        // Two cycles after the CPU regains the bus reaches the completion
        // edge. A real MMIO read occupies this boundary, returning the old
        // value before the following read observes the clear state.
        bus.tick(3);
        assert_eq!(bus.dma.channels[6].channel_control, 0x0000_0002);
    }

    #[test]
    fn dma_base_above_two_mib_follows_the_build_ram_size() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        bus.dma.dpcr = 1 << (6 * 4 + 3);
        // OTC writes its first link word at `base`. 0x0020_0010 is just past
        // retail RAM: it wraps to 0x10 there, and lands in place on a devkit
        // build with 8 MiB.
        bus.dma.channels[6].base = 0x0020_0010;
        bus.dma.channels[6].block_control = 4;
        bus.dma.channels[6].channel_control = 0x1100_0002;

        bus.run_dma_channel(6);

        let landed = if crate::ram::SIZE > 0x0020_0010 {
            0x0020_0010
        } else {
            0x10
        };
        let other = if landed == 0x10 { 0x0020_0010 } else { 0x10 };
        assert_eq!(read_ram_u32(&bus.ram[..], landed), 0x0020_000c);
        if other < bus.ram.len() as u32 {
            assert_eq!(read_ram_u32(&bus.ram[..], other), 0);
        }
    }

    #[test]
    fn mdec_decode_dma0_completes_with_final_dma1() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        seed_one_macroblock_decode(&mut bus);
        enable_mdec_dma(&mut bus);

        bus.dma.channels[0].base = 0x100;
        bus.dma.channels[0].block_control = 6;
        bus.dma.channels[0].channel_control = 0x0100_0201;
        bus.run_dma_channel(0);

        assert_eq!(bus.scheduler.target(EventSlot::MdecInDma), None);
        assert_ne!(bus.dma.channels[0].channel_control & (1 << 24), 0);

        bus.dma.channels[1].base = 0x200;
        bus.dma.channels[1].block_control = 192;
        bus.dma.channels[1].channel_control = 0x0100_0200;
        bus.run_dma_channel(1);

        assert_eq!(
            bus.scheduler.target(EventSlot::MdecOutDma),
            Some(192 * MDEC_OUT_CYCLES_PER_WORD)
        );
        assert_ne!(bus.dma.channels[0].channel_control & (1 << 24), 0);
        assert_ne!(bus.dma.channels[1].channel_control & (1 << 24), 0);

        bus.tick((192 * MDEC_OUT_CYCLES_PER_WORD + 1) as u32);
        assert_eq!(bus.dma.channels[0].channel_control & (1 << 24), 0);
        assert_eq!(bus.dma.channels[1].channel_control & (1 << 24), 0);
    }

    #[test]
    fn pending_mdec_dma1_fires_after_dma0_produces_output() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        seed_one_macroblock_decode(&mut bus);
        enable_mdec_dma(&mut bus);

        bus.dma.channels[1].base = 0x200;
        bus.dma.channels[1].block_control = 192;
        bus.dma.channels[1].channel_control = 0x0100_0200;
        bus.run_dma_channel(1);

        assert_eq!(bus.scheduler.target(EventSlot::MdecOutDma), None);
        assert_ne!(bus.dma.channels[1].channel_control & (1 << 24), 0);

        bus.dma.channels[0].base = 0x100;
        bus.dma.channels[0].block_control = 6;
        bus.dma.channels[0].channel_control = 0x0100_0201;
        bus.run_dma_channel(0);

        assert_eq!(bus.scheduler.target(EventSlot::MdecInDma), None);
        assert_eq!(
            bus.scheduler.target(EventSlot::MdecOutDma),
            Some(192 * MDEC_OUT_CYCLES_PER_WORD)
        );
        assert_ne!(read_ram_u32(&bus.ram[..], 0x200), 0);
    }

    #[test]
    fn mdec_mono_dma1_completes_with_zero_block_count_encoding() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        enable_mdec_dma(&mut bus);
        bus.mdec.write32(crate::mdec::MDEC_CTRL_STAT, 0x6000_0000);
        bus.mdec.write32(crate::mdec::MDEC_CMD_DATA, 0x4000_0001);
        bus.mdec.dma_write_in(&[0x0101_0101; 32]);
        bus.mdec.write32(crate::mdec::MDEC_CMD_DATA, 0x2000_0001);
        bus.mdec.dma_write_in(&[0xfe00_0000]);

        bus.dma.channels[1].base = 0x200;
        // The build-158 test binary uses BS=0x20 even though its 4-bit
        // sample is only eight words, leaving the block-count field zero.
        bus.dma.channels[1].block_control = 0x20;
        bus.dma.channels[1].channel_control = 0x0100_0200;
        bus.run_dma_channel(1);

        assert_eq!(
            bus.scheduler.target(EventSlot::MdecOutDma),
            Some(32 * MDEC_OUT_CYCLES_PER_WORD)
        );
        bus.tick((32 * MDEC_OUT_CYCLES_PER_WORD + 1) as u32);
        assert_eq!(bus.dma.channels[1].channel_control & (1 << 24), 0);
        assert_eq!(read_ram_u32(&bus.ram[..], 0x200), 0x8888_8888);
    }

    #[test]
    fn mdec_dma0_waits_for_the_data_in_request() {
        // Hardware tests v1.26, sequence E: with the enable lost, a table
        // upload kicked over DMA0 moves nothing and CHCR stays busy.
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        enable_mdec_dma(&mut bus);
        bus.mdec.write32(crate::mdec::MDEC_CMD_DATA, 0x6000_0000);
        bus.dma.channels[0].base = 0x100;
        bus.dma.channels[0].block_control = 0x0001_0020;
        bus.dma.channels[0].channel_control = 0x0100_0201;
        bus.run_dma_channel(0);
        bus.tick(1000);
        assert_ne!(bus.dma.channels[0].channel_control & (1 << 24), 0);
        assert_eq!(bus.scheduler.target(EventSlot::MdecInDma), None);
        assert_eq!(bus.mdec.params_seen(), 0);

        // An enable written afterwards raises the request and frees it.
        bus.write32(crate::mdec::MDEC_CTRL_STAT, 0x6000_0000);
        assert_eq!(bus.mdec.params_seen(), 32);
        bus.tick(1000);
        assert_eq!(bus.dma.channels[0].channel_control & (1 << 24), 0);
    }

    #[test]
    fn mdec_parked_request_survives_disabled_dma_channel() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        enable_mdec_dma(&mut bus);
        bus.mdec.write32(crate::mdec::MDEC_CMD_DATA, 0x6000_0000);
        bus.dma.channels[0].base = 0x100;
        bus.dma.channels[0].block_control = 0x0001_0020;
        bus.dma.channels[0].channel_control = 0x0100_0201;
        bus.run_dma_channel(0);
        assert!(bus.mdec.dma_in_waiting());
        bus.write32(Dma::BASE + Dma::DPCR_OFFSET, 0);
        bus.write32(crate::mdec::MDEC_CTRL_STAT, 0x6000_0000);
        assert_eq!(bus.mdec.params_seen(), 0);
        assert!(
            bus.mdec.dma_in_waiting(),
            "DPCR must not erase the parked kick"
        );
        bus.write32(Dma::BASE + Dma::DPCR_OFFSET, (1 << 3) | (1 << 7));
        bus.write32(crate::mdec::MDEC_CTRL_STAT, 0x6000_0000);
        assert_eq!(bus.mdec.params_seen(), 32);
        bus.tick(1000);
        assert_eq!(bus.dma.channels[0].channel_control & (1 << 24), 0);
    }

    #[test]
    fn mdec_enable_written_right_behind_a_reset_is_lost() {
        let mut bus = Bus::new(synthetic_bios()).unwrap();
        enable_mdec_dma(&mut bus);
        bus.write32(crate::mdec::MDEC_CTRL_STAT, 0x8000_0000);
        bus.write32(crate::mdec::MDEC_CTRL_STAT, 0x6000_0000);
        // The swallowed word reads back until the reset completes.
        assert_eq!(bus.read32(crate::mdec::MDEC_CTRL_STAT), 0x6000_0000);
        assert!(!bus.mdec.dma_in_enabled());
        bus.tick(100);
        assert_eq!(bus.read32(crate::mdec::MDEC_CTRL_STAT), 0x8004_0000);
        assert!(!bus.mdec.dma_in_enabled());
    }

    fn enable_mdec_dma(bus: &mut Bus) {
        bus.dma.dpcr = (1 << 3) | (1 << 7);
    }

    fn seed_one_macroblock_decode(bus: &mut Bus) {
        // Silicon feeds DMA0 only on the data-in request, which needs the
        // enable.
        bus.mdec.write32(crate::mdec::MDEC_CTRL_STAT, 0x6000_0000);
        bus.mdec.write32(crate::mdec::MDEC_CMD_DATA, 0x4000_0001);
        bus.mdec.dma_write_in(&[0x01_01_01_01; 32]);
        bus.mdec.write32(crate::mdec::MDEC_CMD_DATA, 0x3000_0006);
        for i in 0..6 {
            let offset = 0x100 + i * 4;
            bus.ram[offset..offset + 4].copy_from_slice(&0xfe00_0010u32.to_le_bytes());
        }
    }
}
