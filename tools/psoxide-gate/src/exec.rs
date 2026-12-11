//! Runs one journey: boots the disc, plays the steps, and judges every
//! checkpoint across the CPU/hardware render matrix.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::img::{Img, Rect, Tolerance};
use crate::journey::{Assert, Journey, Step};
use crate::machine::{button_mask, tape_end, Boot, Machine};
use crate::render::HwSet;
use crate::symbols::Symbols;
use emulator_core::conformance::Rule;

pub(crate) mod digest;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Pass,
    Fail,
    /// Failed, and marked `expect_fail`.
    XFail,
    /// Passed although marked `expect_fail`: remove the marker.
    XPass,
    /// Could not be evaluated for a stated, benign reason.
    Skip,
    /// A golden compare the journey excludes on the running hardware (`golden_on`). Not a
    /// pass: it is counted and reported on its own.
    GoldenSkipped,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Status::Pass => "PASS",
            Status::Fail => "FAIL",
            Status::XFail => "XFAIL",
            Status::XPass => "XPASS",
            Status::Skip => "SKIP",
            Status::GoldenSkipped => "SKIPPED",
        }
    }
    pub fn is_failure(self) -> bool {
        matches!(self, Status::Fail | Status::XPass)
    }
}

/// A target spelled as `--hardware` takes it, for messages.
fn hardware_spec(t: &emulator_core::HardwareTarget) -> String {
    use emulator_core::hardware_target::{CdAckModel, GpuIrqModel, Implementation};
    let cd_ack = match t.cd_ack {
        CdAckModel::Any => "",
        _ => ",cd-ack=strict",
    };
    let console = match t.implementation {
        Implementation::Real => return format!("real{cd_ack}"),
        _ => "mister",
    };
    let irq = match t.gpu_irq {
        GpuIrqModel::Reliable => "reliable",
        GpuIrqModel::Never => "never",
        GpuIrqModel::Core => "core",
        GpuIrqModel::Parity => "parity",
        _ => "exact",
    };
    format!("{console},gpu-irq={irq}{cd_ack},seed={}", t.seed)
}

fn checked_assert(name: String, outcome: Result<(bool, String), String>, a: &Assert) -> Check {
    let (status, mut detail) = match outcome {
        Err(error) => (Status::Fail, error),
        Ok((ok, detail)) => (
            match (ok, a.expect_fail) {
                (true, false) => Status::Pass,
                (false, false) => Status::Fail,
                (false, true) => Status::XFail,
                (true, true) => Status::XPass,
            },
            detail,
        ),
    };
    if let Some(note) = &a.note {
        detail.push_str(&format!(" [{note}]"));
    }
    Check {
        name,
        status,
        detail,
    }
}

#[derive(Clone, Debug)]
pub struct Check {
    pub name: String,
    pub status: Status,
    pub detail: String,
}

/// Everything captured at one checkpoint.
pub struct Capture {
    pub comparison: crate::compare::Layout,
    /// Actual captured video-frame identity when recorded; ticks are a separate clock.
    pub frame: Option<u64>,
    /// Native-resolution text/HUD regions declared by the journey.
    pub strict: Vec<Rect>,
    pub cpu: Img,
    pub golden: Option<Img>,
    pub golden_error: Option<String>,
    /// `(scale, frame)` per hardware scale.
    pub hw: Vec<(u32, Img)>,
    pub hw_skip: Option<String>,
}

pub struct Group {
    /// Checkpoint name, or `step N` for bare asserts.
    pub name: String,
    pub label: Option<String>,
    pub tick: u64,
    pub capture: Option<Capture>,
    pub checks: Vec<Check>,
    /// Whether this checkpoint wants its golden (re)written by `bless`.
    pub wants_golden: bool,
}

pub struct JourneyResult {
    pub name: String,
    pub title: String,
    pub disc: PathBuf,
    pub disc_id: String,
    pub groups: Vec<Group>,
    /// Set when the journey could not finish (guest fault, timeout, bad setup).
    pub abort: Option<String>,
    pub ticks: u64,
    pub emu_secs: f64,
    pub wall: Duration,
    pub hw_adapter: Option<String>,
    pub notes: Vec<String>,
    pub cards: Vec<crate::card::CardImage>,
    /// GP0(1Fh) commands the guest issued: the one command the hardware target changes.
    /// `None` when the journey did not run to a count (an abort before boot).
    pub gp0_irq_commands: Option<u64>,
    /// The conformance check's rules the guest broke (docs/conformance.md); empty when it
    /// broke none, `None` when the journey did not run to a count.
    pub conformance: Option<Vec<ConformanceHit>>,
    /// CD-ROM acknowledges the guest wrote, broken rule or not (`None`: not counted).
    pub cd_acknowledges: Option<u64>,
    /// MDEC commands that took parameter words, broken rule or not (`None`: not counted).
    pub mdec_commands: Option<u64>,
    /// Where the verdict came from (see `receipt`).
    pub receipt: crate::receipt::State,
    /// What the run did besides its checks.
    pub facts: RunFacts,
}

/// What a run did besides its checks, for the summary line and the receipt.
#[derive(Clone, Debug, Default)]
pub struct RunFacts {
    /// The `--pad` that replaced the journey's own pad, if one was given.
    pub pad_override: Option<crate::journey::PadMode>,
    /// The behaviour areas the run exercised, `area=version` (see `behaviour`); `None` when
    /// it did not boot.
    pub areas: Option<Vec<String>>,
    /// The run digest (see `behaviour::RunDigest`); `None` when it did not boot.
    pub digest: Option<String>,
    /// GP0(1Fh) words the CPU wrote in command position (`Gpu::gp0_irq_write_count`), executed
    /// or not; `None` when not counted (no boot, or a receipt from a gate that did not keep it).
    pub gp0_irq_writes: Option<u64>,
    /// The journey names `golden_on` at some checkpoint: which goldens it compares depends on
    /// the model, so no other model can take this run's check list.
    pub golden_on: bool,
    /// MDEC command words the guest wrote (`Mdec::commands_seen`): with none, the MDEC status
    /// request bits never rise, so `mdec-req=hidden` reads the same status; `None` when not
    /// counted.
    pub mdec_command_writes: Option<u64>,
    /// Room retries (`Journey::retry`), each `room:cause@tick`, in order.
    pub retries: Vec<String>,
}

impl JourneyResult {
    pub fn checks(&self) -> impl Iterator<Item = &Check> {
        self.groups.iter().flat_map(|g| g.checks.iter())
    }
    pub fn failures(&self) -> usize {
        self.checks().filter(|c| c.status.is_failure()).count() + usize::from(self.abort.is_some())
    }
    pub fn passed(&self) -> bool {
        self.failures() == 0
    }
    pub fn count(&self, s: Status) -> usize {
        self.checks().filter(|c| c.status == s).count()
    }
    /// One line for the fleet summary.
    pub fn summary(&self) -> String {
        let verdict = if self.passed() { "PASS" } else { "FAIL" };
        // `pad=MODE` sits between the name and the check count when `--pad` was given.
        let pad = self
            .facts
            .pad_override
            .map_or(String::new(), |p| format!("pad={} ", p.name()));
        let mut s = format!(
            "{verdict} {:<14} {pad}{} checks: {} pass, {} fail",
            self.name,
            self.checks().count(),
            self.count(Status::Pass),
            self.count(Status::Fail),
        );
        for (st, word) in [
            (Status::XFail, "xfail"),
            (Status::XPass, "xpass"),
            (Status::Skip, "skip"),
            (Status::GoldenSkipped, "golden skipped (hardware)"),
        ] {
            let n = self.count(st);
            if n > 0 {
                s.push_str(&format!(", {n} {word}"));
            }
        }
        s.push_str(&format!(
            " | {} ticks ({:.0} s emulated) in {:.1} s | disc {}",
            self.ticks,
            self.emu_secs,
            self.wall.as_secs_f64(),
            self.disc_id
        ));
        if let Some(n) = self.gp0_irq_commands {
            s.push_str(&format!(" | GP0(1Fh) {n}"));
        }
        if !self.facts.retries.is_empty() {
            s.push_str(&format!(
                " | retries {}: {}",
                self.facts.retries.len(),
                self.facts.retries.join(", ")
            ));
        }
        if let Some(a) = &self.abort {
            s.push_str(&format!(" | ABORTED: {a}"));
        }
        s
    }

    /// The conformance line: `CONFORMANCE <name> clean`, or each rule broken with its count
    /// and first guest PC. `None` when there is nothing to say (no count, or clean and no rule
    /// enforced). With some rules enforced, a broken rule outside them says `[not enforced]`.
    pub fn conformance_line(&self, enforced: &[Rule]) -> Option<String> {
        let asked = !enforced.is_empty();
        let hits = self.conformance.as_ref()?;
        let mdec = match self.mdec_commands {
            Some(n) if n != 0 => format!(", {n} MDEC commands"),
            _ => String::new(),
        };
        let context = match (self.cd_acknowledges, self.gp0_irq_commands) {
            (Some(acks), Some(gp0)) => format!(" ({acks} CD acknowledges, {gp0} GP0(1Fh){mdec})"),
            _ => String::new(),
        };
        if hits.is_empty() {
            return asked.then(|| format!("CONFORMANCE {} clean{context}", self.name));
        }
        let rules: Vec<String> = hits
            .iter()
            .map(|h| {
                if asked && !enforced.contains(&h.rule) {
                    format!("{} [not enforced]", h.describe())
                } else {
                    h.describe()
                }
            })
            .collect();
        Some(format!(
            "CONFORMANCE {} {}{context}",
            self.name,
            rules.join("; ")
        ))
    }

    /// CD acknowledge conformance hits, or `None` when uncounted.
    pub fn cd_ack_hits(&self) -> Option<u64> {
        let hits = self.conformance.as_ref()?;
        Some(
            hits.iter()
                .filter(|h| h.rule.is_cd_ack())
                .map(|h| h.hits)
                .sum(),
        )
    }
}

/// One conformance rule the guest broke in a run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConformanceHit {
    pub rule: emulator_core::conformance::Rule,
    pub hits: u64,
    pub first_pc: Option<u32>,
    /// The symbol at or below `first_pc` and the offset into it, when the map has one.
    pub symbol: Option<(String, u32)>,
}

impl ConformanceHit {
    /// `rule=N first at 0x80012340 (psx_io::cd::ack_irq+0x10)`.
    pub fn describe(&self) -> String {
        let at = match (self.first_pc, &self.symbol) {
            (Some(pc), Some((name, 0))) => format!("{pc:#010x} ({name})"),
            (Some(pc), Some((name, off))) => format!("{pc:#010x} ({name}+{off:#x})"),
            (Some(pc), None) => format!("{pc:#010x}"),
            (None, _) => "unknown pc".to_string(),
        };
        format!("{}={} first at {at}", self.rule.id(), self.hits)
    }
}

/// The rules of `report` that were broken, with their first PCs looked up in `syms`.
fn conformance_hits(
    report: &emulator_core::conformance::Report,
    syms: &Symbols,
) -> Vec<ConformanceHit> {
    report
        .hits()
        .map(|f| ConformanceHit {
            rule: f.rule,
            hits: f.hits,
            first_pc: f.first_pc,
            symbol: f.first_pc.and_then(|pc| syms.nearest(pc)),
        })
        .collect()
}

/// The rules `--conformance[=RULES]` enforces: `all`, or rule ids separated by commas.
///
/// # Errors
///
/// An unknown or empty id, naming the known ones.
pub fn parse_conformance(spec: &str) -> Result<Vec<Rule>, String> {
    if spec.trim() == "all" {
        return Ok(Rule::ALL.to_vec());
    }
    let mut picked = Vec::new();
    for id in spec.split(',').map(str::trim) {
        let rule = Rule::from_id(id).ok_or_else(|| {
            let known: Vec<&str> = Rule::ALL.iter().map(|r| r.id()).collect();
            format!(
                "--conformance: unknown rule `{id}`; expected `all` or some of {}",
                known.join(", ")
            )
        })?;
        if !picked.contains(&rule) {
            picked.push(rule);
        }
    }
    // Report order, so `a,b` and `b,a` are one selection (and one receipt key).
    picked.sort_by_key(|r| Rule::ALL.iter().position(|a| a == r));
    Ok(picked)
}

/// The `--conformance` group: one check per rule. An enforced rule the guest broke fails; one
/// outside the selection is a skip that still names the hits.
fn conformance_group(hits: &[ConformanceHit], enforced: &[Rule], tick: u64) -> Group {
    let checks = Rule::ALL
        .iter()
        .map(|&rule| {
            let hit = hits.iter().find(|h| h.rule == rule);
            let on = enforced.contains(&rule);
            Check {
                name: rule.id().into(),
                status: match (hit, on) {
                    (Some(_), true) => Status::Fail,
                    (Some(_), false) => Status::Skip,
                    (None, _) => Status::Pass,
                },
                detail: match hit {
                    None => format!("never: {}", rule.summary()),
                    Some(h) if on => format!("{}: {}", h.describe(), rule.summary()),
                    Some(h) => format!("not enforced: {}: {}", h.describe(), rule.summary()),
                },
            }
        })
        .collect();
    Group {
        name: "conformance".into(),
        label: None,
        tick,
        capture: None,
        checks,
        wants_golden: false,
    }
}

pub struct RunOptions {
    pub disc: PathBuf,
    pub repo_root: PathBuf,
    pub golden_dir: PathBuf,
    pub use_hw: bool,
    /// Override the journey's scales (e.g. `--scales 1`).
    pub scales: Option<Vec<u32>>,
    pub verbose: bool,
    pub strict: bool,
    pub trace_failures: bool,
    pub trace_state: Vec<String>,
    pub trace_checkpoint: Vec<String>,
    /// Write the per-tick CSV here (see `tick_log`).
    pub tick_log: Option<PathBuf>,
    pub tick_log_ram: Vec<crate::tick_log::WordSpec>,
    /// One tick-log row per pad poll instead of per tick.
    pub tick_log_polls: bool,
    /// Write a fetch trace here over these port-1 polls (see `Machine::fetch_trace`).
    pub fetch_trace: Option<(PathBuf, u64, u64)>,
    /// Check every pad poll for a torn read (see `Machine::pad_audit`).
    pub audit_pad: bool,
    /// Fail the journey when the guest breaks one of these conformance rules
    /// (`--conformance[=RULES]`); empty: none enforced.
    pub conformance: Vec<Rule>,
    pub journey_path: PathBuf,
    pub artifact_dir: PathBuf,
}

fn release_requirements(journey: &Journey, scales: &[u32], use_hw: bool) -> Result<(), String> {
    if !use_hw {
        return Err("release gate requires hardware rendering".into());
    }
    if !scales.contains(&1) || !scales.contains(&3) {
        return Err("release gate requires hardware scales 1 and 3".into());
    }
    if journey.checkpoints().next().is_none() {
        return Err("release gate requires at least one checkpoint".into());
    }
    if journey.checkpoints().any(|s| s.no_matrix) {
        return Err("release gate requires the render matrix at every checkpoint".into());
    }
    Ok(())
}

pub fn disc_id(cue_or_bin: &Path) -> String {
    let target = if cue_or_bin
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("cue"))
    {
        std::fs::read_to_string(cue_or_bin)
            .ok()
            .and_then(|t| {
                t.lines().find_map(|l| {
                    let l = l.trim();
                    let rest = l.strip_prefix("FILE")?.trim();
                    let name = if let Some(r) = rest.strip_prefix('"') {
                        r.split('"').next()?.to_string()
                    } else {
                        rest.split_whitespace().next()?.to_string()
                    };
                    Some(cue_or_bin.parent().unwrap_or(Path::new(".")).join(name))
                })
            })
            .unwrap_or_else(|| cue_or_bin.to_path_buf())
    } else {
        cue_or_bin.to_path_buf()
    };
    let Ok(mut file) = std::fs::File::open(&target) else {
        return "missing or unreadable".into();
    };
    let Ok(hash) = digest::sha256_of(&mut file) else {
        return "unreadable".into();
    };
    hash.iter().take(6).map(|b| format!("{b:02x}")).collect()
}

/// Parse and bind a tape from the same bytes that are reported in the receipt.
/// Rebase changes only the in-memory poll origin, never the recorded file.
fn load_step_tape(
    file: &Path,
    label: &str,
    rebase: bool,
    current_poll: u64,
) -> Result<(emulator_core::input_tape::Tape, String), String> {
    let raw = std::fs::read(file).map_err(|error| format!("read {}: {error}", file.display()))?;
    let mut tape = emulator_core::input_tape::tape_from_bytes(&raw)
        .map_err(|error| format!("{}: {error}", file.display()))?;
    if tape.clock != emulator_core::input_tape::TapeClock::PadPoll || tape.samples.is_empty() {
        return Err("gate tape must contain nonempty poll-bound samples".into());
    }
    let recorded_start = tape.start_poll;
    if rebase {
        tape.start_poll = current_poll;
    }
    let end = tape_end(&tape)?;
    let note = format!(
        "poll-bound tape {label} SHA256 {} recorded_start_poll {recorded_start} effective_start_poll {} samples {} end_poll {end}",
        crate::card::hash(&raw),
        tape.start_poll,
        tape.samples.len()
    );
    Ok((tape, note))
}

impl crate::machine::PadAudit {
    /// The report group: one check that no poll was read torn.
    fn group(&self, tick: u64) -> Group {
        let detail = match &self.first_torn {
            None => format!("{} pad polls, none torn", self.polls),
            Some((at, word, states)) => format!(
                "{} of {} pad polls torn; the first at tick {at}: the game read {word:#06x}, \
                 the pad had been set to {:04x?} while it ran",
                self.torn, self.polls, states
            ),
        };
        Group {
            name: "pad audit".into(),
            label: None,
            tick,
            capture: None,
            checks: vec![Check {
                name: "no torn pad poll".into(),
                status: if self.torn == 0 {
                    Status::Pass
                } else {
                    Status::Fail
                },
                detail,
            }],
            wants_golden: false,
        }
    }
}

fn replay_complete(
    tape_end_poll: Option<u64>,
    polls: u64,
    cut_pending: bool,
    cut_hit: bool,
    injected_complete: bool,
) -> bool {
    cut_hit || (!cut_pending && tape_end_poll.is_some_and(|end| polls >= end)) || injected_complete
}

struct Run<'a> {
    journey: &'a Journey,
    opts: &'a RunOptions,
    /// The hardware model this run emulates (`golden_on` is matched against it).
    hardware: emulator_core::HardwareTarget,
    m: Machine,
    hw: Option<HwSet>,
    syms: Symbols,
    trace: Option<crate::trace::Trace>,
    groups: Vec<Group>,
    /// CPU frame of every checkpoint so far, for `frame_diff`.
    shots: std::collections::BTreeMap<String, Img>,
    initial_card: Vec<u8>,
    cards: Vec<crate::card::CardImage>,
    notes: Vec<String>,
    /// `expr` conditions parsed and bound to this run's symbols, by source text, so a per-tick
    /// wait pays for the parse and the symbol lookups once.
    exprs:
        std::cell::RefCell<std::collections::HashMap<String, Result<crate::expr::Program, String>>>,
    /// Tick limits of the loops being run, outermost first.
    deadlines: Deadlines,
    /// Set by `tick` when it refused a tick because a loop's timeout ran out: the index in
    /// `deadlines` of the outermost loop that expired.
    expired: Option<usize>,
    /// One entry per loop site, for the report.
    loops: Vec<LoopStat>,
    /// Every checkpoint so far, for the run digest.
    digest: crate::behaviour::RunDigest,
    /// A hardware-renderer frame was captured.
    hw_captured: bool,
    /// The room a retry goes back to (`Journey::retry`).
    room: Option<Room>,
    /// Room retries so far, `room:cause@tick`.
    retries: Vec<String>,
}

/// What a `room` step kept: the machine, and the report as it stood, so a retry leaves no
/// trace of the failed try but its line.
struct Room {
    name: String,
    /// The step the room's replay starts at.
    next: usize,
    saved: crate::machine::Saved,
    tries: u32,
    groups: usize,
    loops: Vec<LoopStat>,
    shots: std::collections::BTreeMap<String, Img>,
    digest: crate::behaviour::RunDigest,
}

/// How `tick_guard` says that `retry.fail` turned true.
const ROOM_FAILED: &str = "room failed: retry.fail holds";

/// Where a step sits: its report name, how to say it in a message, and the loop site it counts
/// under. A top-level step is `step 7`; a step in iteration 3 of that loop is `step 7.i3.2`.
struct At {
    name: String,
    text: String,
    site: String,
}

impl At {
    fn top(index: usize, step: &Step) -> At {
        let n = index + 1;
        At {
            name: format!("step {n}"),
            text: format!("step {n}"),
            site: format!("step {n}{}", tag(step)),
        }
    }

    /// Step `j` (1-based) of the body of this loop step, in iteration `iter`.
    fn child(&self, iter: u64, j: usize, step: &Step) -> At {
        At {
            name: format!("{}.i{iter}.{j}", self.name),
            text: format!("{}, iteration {iter}, step {j}", self.text),
            site: format!("{} > step {j}{}", self.site, tag(step)),
        }
    }
}

fn tag(step: &Step) -> String {
    step.label
        .as_deref()
        .or(step.block.as_deref())
        .map(|l| format!(" `{l}`"))
        .unwrap_or_default()
}

/// What the report says of one loop site (a loop step, wherever it was reached from).
#[derive(Clone)]
struct LoopStat {
    site: String,
    limit: u64,
    /// Iterations taken by each run of the loop (a nested loop runs once per outer iteration).
    runs: Vec<u64>,
    ticks: u64,
    /// The last run aborted the journey.
    failed: bool,
}

/// Tick limits of the loops in progress. A loop's timeout covers everything inside it, so the
/// outer limits keep applying to the inner loops.
struct Deadlines {
    frames: Vec<u64>,
    /// Smallest limit, `u64::MAX` with no loop, so the per-tick test is one comparison.
    soonest: u64,
}

impl Default for Deadlines {
    fn default() -> Deadlines {
        Deadlines::new()
    }
}

impl Deadlines {
    fn new() -> Deadlines {
        Deadlines {
            frames: Vec::new(),
            soonest: u64::MAX,
        }
    }

    fn push(&mut self, limit: u64) {
        self.frames.push(limit);
        self.soonest = self.soonest.min(limit);
    }

    fn pop(&mut self) {
        self.frames.pop();
        self.soonest = self.frames.iter().copied().min().unwrap_or(u64::MAX);
    }

    /// The outermost loop whose limit `now` has reached.
    fn expired(&self, now: u64) -> Option<usize> {
        if now < self.soonest {
            return None;
        }
        self.frames.iter().position(|&limit| now >= limit)
    }
}

/// How a loop ended.
#[derive(Debug, PartialEq, Eq)]
enum LoopEnd {
    /// `until` held after this many iterations.
    Held(u64),
    /// `until` was still false after `max_iter` iterations.
    MaxIter(u64),
    /// The loop's tick limit ran out.
    TimedOut(u64),
    /// Something inside failed (already reported there).
    Failed(u64, String),
}

/// The loop control, apart from the machine: check `until` before each iteration, run the body,
/// stop at `max_iter` or when the body fails. `timed_out` tells a body failure that is this
/// loop's tick limit from any other.
fn drive_loop<S>(
    state: &mut S,
    max_iter: u64,
    mut holds: impl FnMut(&mut S) -> bool,
    mut body: impl FnMut(&mut S, u64) -> Result<(), String>,
    timed_out: impl Fn(&S) -> bool,
) -> LoopEnd {
    let mut iterations = 0;
    loop {
        if holds(state) {
            return LoopEnd::Held(iterations);
        }
        if timed_out(state) {
            return LoopEnd::TimedOut(iterations);
        }
        if iterations >= max_iter {
            return LoopEnd::MaxIter(iterations);
        }
        iterations += 1;
        if let Err(e) = body(state, iterations) {
            return if timed_out(state) {
                LoopEnd::TimedOut(iterations)
            } else {
                LoopEnd::Failed(iterations, e)
            };
        }
    }
}

/// Run one journey. The disc fingerprint (a SHA-256 over the whole image) only labels the
/// report, so it is computed on its own thread beside the journey instead of before it.
pub fn run_journey(journey: &Journey, opts: &RunOptions) -> JourneyResult {
    let disc = opts.disc.clone();
    let fingerprint = std::thread::spawn(move || disc_id(&disc));
    let mut result = run_journey_inner(journey, opts);
    result.facts.golden_on = journey.golden_on_anywhere();
    result.disc_id = fingerprint
        .join()
        .unwrap_or_else(|_| "unreadable".to_string());
    result
}

fn run_journey_inner(journey: &Journey, opts: &RunOptions) -> JourneyResult {
    let start = Instant::now();
    let mut result = JourneyResult {
        name: journey.name.clone(),
        title: journey
            .title
            .clone()
            .unwrap_or_else(|| journey.name.clone()),
        disc: opts.disc.clone(),
        disc_id: String::new(),
        groups: Vec::new(),
        abort: None,
        ticks: 0,
        emu_secs: 0.0,
        wall: Duration::ZERO,
        hw_adapter: None,
        notes: Vec::new(),
        cards: Vec::new(),
        gp0_irq_commands: None,
        conformance: None,
        cd_acknowledges: None,
        mdec_commands: None,
        receipt: crate::receipt::State::Off,
        facts: Default::default(),
    };
    let scales = opts
        .scales
        .clone()
        .unwrap_or_else(|| journey.render.scales.clone());
    let unique: std::collections::BTreeSet<u32> = scales.iter().copied().collect();
    if scales.iter().any(|s| *s == 0 || *s > 8) || unique.len() != scales.len() {
        result.abort = Some("hardware scales must be unique and within 1..=8".into());
        return result;
    }
    if opts.strict {
        if let Err(e) = release_requirements(journey, &scales, opts.use_hw) {
            result.abort = Some(e);
            return result;
        }
    }
    let want_hw = opts.use_hw && journey.needs_hw() && !scales.is_empty();
    let mut m = match Machine::boot(&Boot {
        disc: &opts.disc,
        pad: journey.pad,
        pad2: journey.pad2,
        memcard: journey.memcard,
        cmd_log: want_hw || opts.trace_failures,
        track_display: journey.uses_display_history(),
    }) {
        Ok(m) => m,
        Err(e) => {
            result.abort = Some(e);
            result.wall = start.elapsed();
            return result;
        }
    };
    if let Some(f) = &journey.card_fixture {
        let path = opts.repo_root.join(&f.path);
        let bytes = match crate::card::load_fixture(&opts.repo_root, f) {
            Ok(bytes) => bytes,
            Err(e) => {
                result.abort = Some(e);
                return result;
            }
        };
        m.bus.attach_memcard_port1(bytes);
        result.notes.push(format!(
            "card fixture {} SHA256 {}",
            path.display(),
            f.sha256
        ));
    }
    let initial_card = crate::card::bytes(&m.bus).unwrap_or_default();
    if journey.card_observe {
        m.card_observer = Some(Default::default());
    }
    let hw = if want_hw {
        match HwSet::new(&scales) {
            Ok(h) => {
                result.hw_adapter = Some(h.adapter.clone());
                Some(h)
            }
            Err(e) => {
                result.abort = Some(format!("hardware renderer: {e}"));
                result.wall = start.elapsed();
                return result;
            }
        }
    } else {
        if journey.needs_hw() && !opts.use_hw {
            result
                .notes
                .push("hardware renderer matrix skipped (--no-hw)".into());
        }
        None
    };

    let mut syms = Symbols::default();
    for (name, addr) in &journey.addr {
        syms.insert(name, *addr);
    }
    for rel in journey.symbols.list() {
        let path = opts.repo_root.join(rel);
        match syms.load(&path) {
            Ok(n) => result
                .notes
                .push(format!("symbols: {n} from {}", path.display())),
            Err(e) => result.notes.push(format!("symbols unavailable: {e}")),
        }
    }

    if opts.trace_failures {
        m.bus.gpu.enable_pixel_tracer();
    }
    if let Some((path, from, to)) = &opts.fetch_trace {
        match crate::fetch_trace::FetchTrace::create(path) {
            Ok(trace) => m.fetch_trace = Some((trace, *from, *to)),
            Err(e) => {
                result.abort = Some(e);
                result.wall = start.elapsed();
                return result;
            }
        }
    }
    if let Some(path) = &opts.tick_log {
        match crate::tick_log::TickLog::create(path, &opts.tick_log_ram, &syms) {
            Ok(mut log) => {
                log.per_poll = opts.tick_log_polls;
                m.tick_log = Some(log);
            }
            Err(e) => {
                result.abort = Some(e);
                result.wall = start.elapsed();
                return result;
            }
        }
    }
    if opts.audit_pad {
        m.pad_audit = Some(Default::default());
    }
    let trace = opts.trace_failures.then(crate::trace::Trace::new);
    let mut run = Run {
        journey,
        opts,
        hardware: emulator_core::HardwareTarget::from_env(),
        m,
        hw,
        syms,
        trace,
        groups: Vec::new(),
        shots: std::collections::BTreeMap::new(),
        initial_card,
        cards: Vec::new(),
        notes: Vec::new(),
        exprs: Default::default(),
        deadlines: Deadlines::new(),
        expired: None,
        loops: Vec::new(),
        digest: Default::default(),
        hw_captured: false,
        room: None,
        retries: Vec::new(),
    };
    run.m.release_pads();
    result.abort = run.play().err();
    if let Some(group) = run.loop_group() {
        run.groups.push(group);
    }
    if let Some(observer) = &run.m.card_observer {
        result.notes.extend(observer.evidence());
    }
    if let Some(audit) = &run.m.pad_audit {
        run.groups.push(audit.group(run.m.ticks));
    }
    result.notes.extend(run.notes);
    result.cards = run.cards;
    result.ticks = run.m.ticks;
    result.emu_secs = run.m.ticks as f64 / 60.0;
    result.gp0_irq_commands = Some(run.m.bus.gpu.gp0_irq_command_count());
    result.facts.gp0_irq_writes = Some(run.m.bus.gpu.gp0_irq_write_count());
    result.facts.mdec_command_writes = Some(run.m.bus.mdec.commands_seen());
    let report = run.m.bus.conformance_report();
    result.cd_acknowledges = Some(report.cd_acknowledges);
    result.mdec_commands = Some(report.mdec_commands);
    let hits = conformance_hits(&report, &run.syms);
    if !opts.conformance.is_empty() {
        run.groups
            .push(conformance_group(&hits, &opts.conformance, run.m.ticks));
    }
    result.conformance = Some(hits);
    result.facts.areas = Some(crate::behaviour::Touched::of(&run.m.bus, run.hw_captured).areas());
    result.facts.digest = Some(std::mem::take(&mut run.digest).finish(run.m.ticks));
    result.facts.retries = std::mem::take(&mut run.retries);
    result.groups = run.groups;
    result.wall = start.elapsed();
    result
}

impl<'a> Run<'a> {
    fn card_step(&mut self, index: usize, step: &Step) -> Result<(), String> {
        if let Some(path) = &step.tape {
            if step.at_poll() {
                // A synchronous tape starts on a poll start: its first sample must not land
                // inside one, and a rebased tape counts from the poll the machine stands on.
                let limit = self.m.ticks.saturating_add(step.timeout.unwrap_or(3600));
                self.on_poll(limit)
                    .map_err(|e| format!("step {}: tape cannot start: {e}", index + 1))?;
            }
            let (tape, note) = load_step_tape(
                &self.opts.repo_root.join(path),
                path,
                step.tape_rebase,
                self.m.bus.port1_completed_polls(),
            )?;
            self.notes.push(note);
            self.m.tape = Some(tape);
        }
        let action = step.card.as_ref();
        if let Some(c) = action {
            if ["power_cut", "irq_during_ack"].contains(&c.action.as_str()) {
                let command = c.command.expect("validated command");
                let count = self
                    .m
                    .bus
                    .port1_memcard_command_histogram()
                    .ok_or("power_cut needs a card")?[usize::from(command)];
                let target = (
                    command,
                    c.byte_index.expect("validated index"),
                    count
                        .checked_add(c.occurrence.unwrap_or(1))
                        .ok_or("command occurrence overflow")?,
                );
                if c.action == "power_cut" {
                    self.m.cut = Some(target);
                } else {
                    self.m.irq_injection = Some((
                        target.0,
                        target.1,
                        target.2,
                        c.ack_lead.expect("validated ACK lead"),
                    ));
                    self.m.injected = None;
                    self.m.irq_ack_seen = None;
                    self.m.irq_missed = None;
                    if let Some(observer) = &mut self.m.card_observer {
                        observer.target_ack = None;
                        observer.target_observed = false;
                        observer.target_overlap = None;
                    }
                }
                self.m.cut_hit = None;
                if step.has_input() {
                    self.m.set_pad(
                        step.port.unwrap_or(1),
                        step.press.iter().fold(0, |m, b| m | button_mask(b)),
                        step.lstick.unwrap_or(Machine::centre()),
                        step.rstick.unwrap_or(Machine::centre()),
                    );
                }
            }
        }
        if self.m.tape.is_some() || self.m.cut.is_some() || self.m.irq_injection.is_some() {
            let timeout = step
                .timeout
                .or_else(|| action.and_then(|c| c.timeout))
                .unwrap_or(3600);
            let tape_end_poll = self.m.tape.as_ref().map(tape_end).transpose()?;
            let mut finished = false;
            let mut run_error = None;
            if step.at_poll() {
                // A synchronous step looks at the replay once per poll and stops at the start of
                // the first poll after the one that read the last sample, whatever video frame
                // that falls in.
                let poll_end = self.m.ticks.saturating_add(timeout);
                loop {
                    if replay_complete(
                        tape_end_poll,
                        self.m.bus.port1_completed_polls(),
                        false,
                        false,
                        false,
                    ) {
                        finished = true;
                        break;
                    }
                    match self.run_to_poll(poll_end) {
                        Ok(true) => {}
                        Ok(false) => break,
                        Err(error) => {
                            run_error = Some(error);
                            break;
                        }
                    }
                }
            } else {
                for _ in 0..timeout {
                    let injected_complete = self.m.tape.is_none()
                        && self.m.injected.is_some()
                        && self
                            .m
                            .card_observer
                            .as_ref()
                            .is_some_and(|o| o.target_observed);
                    if replay_complete(
                        tape_end_poll,
                        self.m.bus.port1_completed_polls(),
                        self.m.cut.is_some(),
                        self.m.cut_hit.is_some(),
                        injected_complete,
                    ) {
                        finished = true;
                        break;
                    }
                    if let Err(error) = self.tick() {
                        run_error = Some(error);
                        break;
                    }
                }
            }
            let injected_complete = self.m.tape.is_none()
                && self.m.injected.is_some()
                && self
                    .m
                    .card_observer
                    .as_ref()
                    .is_some_and(|o| o.target_observed);
            finished |= replay_complete(
                tape_end_poll,
                self.m.bus.port1_completed_polls(),
                self.m.cut.is_some(),
                self.m.cut_hit.is_some(),
                injected_complete,
            );
            self.m.tape = None;
            if step.at_poll() {
                self.m.release_pads_at_poll();
            } else {
                self.m.release_pads();
            }
            if let Some(error) = run_error {
                return Err(error);
            }
            if action.is_some_and(|c| c.action == "irq_during_ack") {
                let ok = self.m.injected.is_some()
                    && self
                        .m
                        .card_observer
                        .as_ref()
                        .is_some_and(|o| o.target_observed);
                let detail = match self.m.injected {
                    Some((now, ack)) => format!("diagnostic VBlank injected at cycle {now}; selected ACK scheduled at {ack}; full pulse covered by actual guest IRQ handler: {ok}; {}", self.m.card_observer.as_ref().and_then(|o| o.target_overlap.as_deref()).unwrap_or("selected full pulse not observed")),
                    None => self.m.irq_missed.clone().unwrap_or_else(|| "diagnostic VBlank did not trigger".into()),
                };
                self.notes.push(detail.clone());
                self.groups.push(Group {
                    name: format!("step {} IRQ fault", index + 1),
                    label: step.label.clone(),
                    tick: self.m.ticks,
                    capture: None,
                    checks: vec![Check {
                        name: "selected IRQ/ACK fault".into(),
                        status: if ok { Status::Pass } else { Status::Fail },
                        detail: detail.clone(),
                    }],
                    wants_golden: false,
                });
                if !ok {
                    return Err(detail);
                }
            }
            if !finished {
                return Err(format!(
                    "step {}: tape or power_cut did not complete within {timeout} ticks",
                    index + 1
                ));
            }
        }
        if let Some(c) = action {
            if c.action == "irq_during_ack" {
                return Ok(());
            }
            let bytes = crate::card::bytes(&self.m.bus)?;
            let name = format!("card-step-{:03}.mcd", index + 1);
            std::fs::create_dir_all(&self.opts.artifact_dir).map_err(|e| e.to_string())?;
            let path = self.opts.artifact_dir.join(&name);
            // A fixture can never be used as the output destination.
            if let Some(f) = &self.journey.card_fixture {
                if path == self.opts.repo_root.join(&f.path) {
                    return Err("card output overlaps fixture".into());
                }
            }
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .map_err(|e| format!("create card receipt {}: {e}", path.display()))?;
            file.write_all(&bytes)
                .and_then(|_| file.sync_all())
                .map_err(|e| format!("persist {}: {e}", path.display()))?;
            let detail = format!(
                "{} at bus cycle {}, retired instructions {}; SHA256 {}; {}",
                c.action,
                self.m.bus.cycles(),
                self.m.cpu.tick(),
                crate::card::hash(&bytes),
                self.m
                    .cut_hit
                    .as_deref()
                    .unwrap_or("explicit snapshot boundary")
            );
            self.notes.push(detail.clone());
            self.cards.push(crate::card::CardImage {
                name,
                bytes: bytes.clone(),
                detail,
            });
            if c.action != "snapshot" {
                let persisted = std::fs::read(&path).map_err(|e| e.to_string())?;
                if persisted != bytes {
                    return Err("persisted card readback differs".into());
                }
                if let Some(observer) = &self.m.card_observer {
                    self.notes.extend(observer.evidence());
                }
                let ticks = self.m.ticks;
                let tick_log = self.m.tick_log.take();
                let fetch_trace = self.m.fetch_trace.take();
                // The audit counts across the reboot; its poll count starts over with the machine.
                let pad_audit = self.m.pad_audit.take();
                self.m = Machine::boot(&Boot {
                    disc: &self.opts.disc,
                    pad: self.journey.pad,
                    pad2: self.journey.pad2,
                    memcard: self.journey.memcard,
                    cmd_log: self.hw.is_some() || self.trace.is_some(),
                    track_display: self.journey.uses_display_history(),
                })?;
                self.m.tick_log = tick_log;
                self.m.fetch_trace = fetch_trace;
                self.m.pad_audit = pad_audit.map(|mut audit| {
                    audit.reboot();
                    audit
                });
                if let Some(log) = self.m.tick_log.as_mut() {
                    log.reboot();
                }
                if let Some(trace) = self.trace.as_mut() {
                    self.m.bus.gpu.enable_pixel_tracer();
                    trace.reboot();
                }
                self.m.bus.attach_memcard_port1(persisted);
                self.m.ticks = ticks;
                self.m.release_pads();
                if self.journey.card_observe {
                    self.m.card_observer = Some(Default::default());
                }
                if self.hw.is_some() {
                    let scales = self
                        .opts
                        .scales
                        .clone()
                        .unwrap_or_else(|| self.journey.render.scales.clone());
                    self.hw = Some(HwSet::new(&scales)?);
                }
            }
        }
        Ok(())
    }

    /// The checks before a tick may start: an expired loop deadline, the journey's tick cap.
    fn tick_guard(&mut self) -> Result<(), String> {
        if let Some(frame) = self.deadlines.expired(self.m.ticks) {
            self.expired = Some(frame);
            return Err(format!("loop timeout reached at tick {}", self.m.ticks));
        }
        if self.m.ticks >= self.journey.max_ticks {
            return Err(format!(
                "journey exceeded max_ticks ({})",
                self.journey.max_ticks
            ));
        }
        if self.room.is_some() {
            if let Some(fail) = self.journey.retry.as_ref().and_then(|r| r.fail.as_ref()) {
                if self.eval_wait(fail, false).0 {
                    return Err(format!("{ROOM_FAILED} at tick {}", self.m.ticks));
                }
            }
        }
        Ok(())
    }

    /// What happens before a tick's first instruction (nothing again when `advance` left the
    /// tick open and goes on with it).
    fn tick_start(&mut self) {
        if self.m.tick_open() {
            return;
        }
        if let Some(hw) = self.hw.as_mut() {
            hw.before_tick(&self.m.bus);
        }
        if self.trace.is_some() {
            self.m.bus.gpu.clear_pixel_owner_stamps();
        }
    }

    /// What happens after a tick's last instruction.
    fn tick_finish(&mut self) {
        if let Some(trace) = self.trace.as_mut() {
            trace.record(self.m.ticks, &self.m.bus.gpu);
        }
        if let Some(hw) = self.hw.as_mut() {
            hw.after_tick(&mut self.m.bus);
        } else if self.trace.is_some() {
            self.m.bus.gpu.drain_completed_cmd_log();
        }
    }

    /// Run one tick, or the rest of the one a poll stop left open.
    fn tick(&mut self) -> Result<(), String> {
        self.tick_guard()?;
        self.tick_start();
        self.m.tick()?;
        self.tick_finish();
        Ok(())
    }

    /// Run to the start of the next pad poll: `Ok(true)` stopped on one, `Ok(false)` the machine
    /// reached tick `until_tick` first. A tick a stop leaves open is finished by the next
    /// `tick` or `run_to_poll`, so ticks, history, hardware frames and the tick log are the same
    /// as without the stop.
    fn run_to_poll(&mut self, until_tick: u64) -> Result<bool, String> {
        loop {
            if !self.m.tick_open() && self.m.ticks >= until_tick {
                return Ok(false);
            }
            self.tick_guard()?;
            self.tick_start();
            let advance = self.m.advance(true)?;
            if advance.tick_done {
                self.tick_finish();
            }
            if advance.at_poll {
                return Ok(true);
            }
        }
    }

    /// Finish the tick a poll stop left open, so a step that works on whole ticks (a frame
    /// wait, a checkpoint) starts where it always did.
    fn settle(&mut self) -> Result<(), String> {
        if self.m.tick_open() {
            self.tick()?;
        }
        Ok(())
    }

    fn ticks(&mut self, n: u64) -> Result<(), String> {
        for _ in 0..n {
            self.tick()?;
        }
        Ok(())
    }

    fn play(&mut self) -> Result<(), String> {
        let journey: &'a Journey = self.journey;
        let mut i = 0;
        while let Some(step) = journey.steps.get(i) {
            if let Some(log) = self.m.tick_log.as_mut() {
                log.set_step(i as u64 + 1);
            }
            if self.opts.verbose {
                eprintln!(
                    "[gate] tick {:>6} step {:>2} {}",
                    self.m.ticks,
                    i + 1,
                    step.label
                        .as_deref()
                        .or(step.checkpoint.as_deref())
                        .unwrap_or("")
                );
            }
            if let Some(name) = &step.room {
                self.enter_room(i, name)?;
                i += 1;
                continue;
            }
            if step.card.is_some() || step.tape.is_some() {
                // A reboot or a tape is not something a room can take back.
                self.room = None;
            }
            match self.run_step(&At::top(i, step), Some(i), step) {
                Ok(()) => i += 1,
                Err(e) => i = self.retry_room(e)?,
            }
        }
        self.settle()
    }

    /// A `room` step: keep the machine and the report as they stand, for `retry_room`. A run
    /// that records what a restore cannot take back (hardware frames, the pixel tracer, a card
    /// fault, a fetch trace or a tick log) plays without retries.
    fn enter_room(&mut self, i: usize, name: &str) -> Result<(), String> {
        let unsupported = self.hw.is_some()
            || self.trace.is_some()
            || self.m.card_observer.is_some()
            || self.m.cut.is_some()
            || self.m.irq_injection.is_some()
            || self.m.fetch_trace.is_some()
            || self.m.tick_log.is_some();
        if unsupported {
            if !self.notes.iter().any(|n| n.starts_with("room retries off")) {
                self.notes.push(
                    "room retries off: this run records what a restore cannot take back".into(),
                );
            }
            self.room = None;
            return Ok(());
        }
        let saved = self.m.save()?;
        if self.opts.verbose {
            eprintln!("[gate] tick {:>6} room {name} saved", self.m.ticks);
        }
        self.room = Some(Room {
            name: name.to_string(),
            next: i + 1,
            saved,
            tries: 0,
            groups: self.groups.len(),
            loops: self.loops.clone(),
            shots: self.shots.clone(),
            digest: self.digest.clone(),
        });
        Ok(())
    }

    /// A top-level step failed with `e`: go back to the room and return the step to play
    /// next, or return `e` when there is no room or it has no retries left.
    fn retry_room(&mut self, e: String) -> Result<usize, String> {
        let (Some(retry), Some(mut room)) = (self.journey.retry.clone(), self.room.take()) else {
            return Err(e);
        };
        let cause = if e.starts_with(ROOM_FAILED) {
            "death"
        } else if e.contains("timed out") || e.contains("timeout") {
            "timeout"
        } else {
            "failed"
        };
        let tick = self.m.ticks;
        let first = e.lines().next().unwrap_or("");
        if room.tries >= retry.per_room || self.retries.len() as u32 >= retry.total {
            let line = format!(
                "RETRY {} {cause} at tick {tick}: no retries left ({} of {} for the room, {} of {} for the journey)",
                room.name,
                room.tries,
                retry.per_room,
                self.retries.len(),
                retry.total
            );
            eprintln!("[gate] {line}");
            self.notes.push(line);
            return Err(e);
        }
        room.tries += 1;
        self.retries.push(format!("{}:{cause}@{tick}", room.name));
        let line = format!(
            "RETRY {} {cause} at tick {tick} (try {} of {} for the room, {} of {} for the journey, after {} ticks of rest): {first}",
            room.name,
            room.tries,
            retry.per_room,
            self.retries.len(),
            retry.total,
            retry.rest * u64::from(room.tries)
        );
        eprintln!("[gate] {line}");
        self.notes.push(line);
        self.m.restore(&room.saved)?;
        self.groups.truncate(room.groups);
        self.loops.clone_from(&room.loops);
        self.shots.clone_from(&room.shots);
        self.digest = room.digest.clone();
        self.deadlines = Deadlines::new();
        self.expired = None;
        let next = room.next;
        let rest = retry.rest * u64::from(room.tries);
        self.room = Some(room);
        if rest > 0 {
            self.settle()?;
            self.ticks(rest)?;
        }
        Ok(next)
    }

    /// One step. `top` is its index when it is a top-level step, the only place card actions,
    /// tapes and checkpoints can be.
    fn run_step(&mut self, at: &At, top: Option<usize>, step: &'a Step) -> Result<(), String> {
        if !step.is_composite() && !step.at_poll() {
            self.settle()?;
        }
        if let Some(i) = top {
            if step.card.is_some() || step.tape.is_some() {
                self.card_step(i, step)?;
            }
        }
        if step.is_composite() {
            return self.composite(at, step);
        }
        self.input_and_wait(at, step)?;
        if let Some(cond) = &step.wait_until {
            let timeout = step.timeout.unwrap_or(3600);
            if step.at_poll() {
                self.wait_until_poll(at, cond, timeout, "wait_until")?;
            } else {
                self.wait_until(at, cond, timeout, "wait_until")?;
            }
        }
        if let Some(i) = top {
            if step.checkpoint.is_some() || !step.asserts.is_empty() {
                self.checkpoint(i, step);
            }
        }
        Ok(())
    }

    /// A block call (once) or a loop (`until`).
    fn composite(&mut self, at: &At, step: &'a Step) -> Result<(), String> {
        let journey: &'a Journey = self.journey;
        let steps: &'a [Step] = match &step.block {
            Some(name) => match journey.block(name) {
                Some(b) => &b.steps,
                None => return Err(format!("{}: unknown block `{name}`", at.text)),
            },
            None => &step.body,
        };
        if let Some(guard) = &step.when {
            if !self.eval_wait(guard, false).0 {
                if self.opts.verbose {
                    eprintln!(
                        "[gate] tick {:>6} {} skipped (when is false)",
                        self.m.ticks, at.text
                    );
                }
                return Ok(());
            }
        }
        let Some(until) = &step.until else {
            return self.run_body(at, steps, 1);
        };
        let max_iter = step.max_iter.unwrap_or(1);
        let timeout = step.timeout.unwrap_or(1);
        let start = self.m.ticks;
        let depth = self.deadlines.frames.len();
        self.deadlines.push(start.saturating_add(timeout));
        let slot = self.loop_slot(&at.site, max_iter);
        let end = drive_loop(
            self,
            max_iter,
            |run| run.eval_wait(until, false).0,
            |run, iteration| {
                if run.opts.verbose {
                    eprintln!(
                        "[gate] tick {:>6} {} iteration {iteration}/{max_iter}",
                        run.m.ticks, at.text
                    );
                }
                run.run_body(at, steps, iteration)
            },
            |run| run.expired == Some(depth),
        );
        self.deadlines.pop();
        let iterations = match &end {
            LoopEnd::Held(n)
            | LoopEnd::MaxIter(n)
            | LoopEnd::TimedOut(n)
            | LoopEnd::Failed(n, _) => *n,
        };
        let stat = &mut self.loops[slot];
        stat.runs.push(iterations);
        stat.ticks += self.m.ticks - start;
        stat.failed = !matches!(end, LoopEnd::Held(_));
        let what = tag(step);
        match end {
            LoopEnd::Held(_) => Ok(()),
            LoopEnd::Failed(_, e) => Err(e),
            LoopEnd::MaxIter(n) => {
                let (_, detail) = self.eval_wait(until, true);
                let msg = format!(
                    "{}{what}: loop still false after max_iter {max_iter} iterations ({n} taken; {detail})",
                    at.text
                );
                Err(self.freeze(at.name.clone(), "loop", msg))
            }
            LoopEnd::TimedOut(n) => {
                self.expired = None;
                let (_, detail) = self.eval_wait(until, true);
                let msg = format!(
                    "{}{what}: loop timed out after {timeout} ticks at iteration {n} of at most {max_iter} ({detail})",
                    at.text
                );
                Err(self.freeze(at.name.clone(), "loop", msg))
            }
        }
    }

    /// The steps of a block or loop body, once.
    fn run_body(&mut self, at: &At, steps: &'a [Step], iteration: u64) -> Result<(), String> {
        for (j, step) in steps.iter().enumerate() {
            let child = at.child(iteration, j + 1, step);
            if self.opts.verbose && step.is_composite() {
                eprintln!("[gate] tick {:>6} {}", self.m.ticks, child.text);
            }
            self.run_step(&child, None, step)?;
        }
        Ok(())
    }

    fn loop_slot(&mut self, site: &str, limit: u64) -> usize {
        if let Some(i) = self.loops.iter().position(|l| l.site == site) {
            return i;
        }
        self.loops.push(LoopStat {
            site: site.to_string(),
            limit,
            runs: Vec::new(),
            ticks: 0,
            failed: false,
        });
        self.loops.len() - 1
    }

    /// One check per loop site: iterations per run, so a journey that starts needing more
    /// iterations than it used to shows up in the report.
    fn loop_group(&self) -> Option<Group> {
        if self.loops.is_empty() {
            return None;
        }
        let checks = self
            .loops
            .iter()
            .map(|l| {
                let total: u64 = l.runs.iter().sum();
                let most = l.runs.iter().max().copied().unwrap_or(0);
                let shown: Vec<String> = l.runs.iter().take(16).map(u64::to_string).collect();
                let more = if l.runs.len() > 16 { ", ..." } else { "" };
                Check {
                    name: format!("loop {}", l.site),
                    status: Status::Pass,
                    detail: format!(
                        "{total} iterations in {} run{} (most in one run {most}, limit {}), {} ticks inside; iterations per run: {}{more}{}",
                        l.runs.len(),
                        if l.runs.len() == 1 { "" } else { "s" },
                        l.limit,
                        l.ticks,
                        shown.join(", "),
                        if l.failed { "; the last run aborted the journey" } else { "" },
                    ),
                }
            })
            .collect();
        Some(Group {
            name: "loops".into(),
            label: None,
            tick: self.m.ticks,
            capture: None,
            checks,
            wants_golden: false,
        })
    }

    fn input_and_wait(&mut self, at: &At, step: &Step) -> Result<(), String> {
        if step.card.is_some() || step.tape.is_some() {
            return Ok(());
        }
        if step.at_poll() {
            return self.input_and_wait_polls(at, step);
        }
        let repeat = step.repeat.unwrap_or(1).max(1);
        for _ in 0..repeat {
            if step.has_input() {
                let port = step.port.unwrap_or(1);
                let held = |press: &[String]| press.iter().fold(0u16, |m, b| m | button_mask(b));
                if !step.press.is_empty() || step.lstick.is_some() || step.rstick.is_some() {
                    self.m.set_pad(
                        port,
                        held(&step.press),
                        step.lstick.unwrap_or(Machine::centre()),
                        step.rstick.unwrap_or(Machine::centre()),
                    );
                }
                if let Some(o) = &step.other {
                    self.m.set_pad(
                        if port == 2 { 1 } else { 2 },
                        held(&o.press),
                        o.lstick.unwrap_or(Machine::centre()),
                        o.rstick.unwrap_or(Machine::centre()),
                    );
                }
                if let Some(cond) = &step.hold_until {
                    with_pad_release(
                        self,
                        |run| run.wait_until(at, cond, step.timeout.unwrap(), "hold_until"),
                        |run| run.m.release_pads(),
                    )?;
                } else {
                    self.ticks(step.hold.unwrap_or(4))?;
                    self.m.release_pads();
                }
            }
            self.ticks(step.wait.unwrap_or(0))?;
        }
        Ok(())
    }

    /// `input_and_wait` for a synchronous step (`sync = "poll"`), in the game's own unit: the
    /// pad is set as a poll starts, whole, and `hold` and `wait` count polls (one per
    /// simulation tick of a game that reads the pad once per tick) instead of video frames.
    /// The step starts on the first poll start at or after the point it is reached, so a
    /// run of synchronous steps goes from poll to poll with no poll between them.
    fn input_and_wait_polls(&mut self, at: &At, step: &Step) -> Result<(), String> {
        let repeat = step.repeat.unwrap_or(1).max(1);
        for _ in 0..repeat {
            self.on_poll(u64::MAX)?;
            if step.has_input() {
                let port = step.port.unwrap_or(1);
                let held = |press: &[String]| press.iter().fold(0u16, |m, b| m | button_mask(b));
                if !step.press.is_empty() || step.lstick.is_some() || step.rstick.is_some() {
                    self.m.set_pad_at_poll(
                        port,
                        held(&step.press),
                        step.lstick.unwrap_or(Machine::centre()),
                        step.rstick.unwrap_or(Machine::centre()),
                    );
                }
                if let Some(o) = &step.other {
                    self.m.set_pad_at_poll(
                        if port == 2 { 1 } else { 2 },
                        held(&o.press),
                        o.lstick.unwrap_or(Machine::centre()),
                        o.rstick.unwrap_or(Machine::centre()),
                    );
                }
                if let Some(cond) = &step.hold_until {
                    with_pad_release(
                        self,
                        |run| {
                            run.wait_until_poll(
                                at,
                                cond,
                                step.timeout.expect("validated: hold_until has a timeout"),
                                "hold_until",
                            )
                        },
                        |run| run.m.release_pads_at_poll(),
                    )?;
                } else {
                    self.polls(step.hold.unwrap_or(4))?;
                    self.m.release_pads_at_poll();
                }
            }
            self.polls(step.wait.unwrap_or(0))?;
        }
        Ok(())
    }

    /// Stand on a poll start: stay if the machine already does, else run to the next.
    /// `until_tick` bounds the run; the game never polling before it is an error.
    fn on_poll(&mut self, until_tick: u64) -> Result<(), String> {
        if !self.m.is_at_poll() && !self.run_to_poll(until_tick)? {
            return Err("the game made no pad poll in time".into());
        }
        Ok(())
    }

    /// Let `n` more pad polls complete, ending on the start of the next. A poll the game
    /// rejects and asks for again (`reader.poll()` does, on a garbled transfer) starts twice and
    /// completes once; it counts once, so the pad is held for the same simulation ticks whatever
    /// the transfers did, which the number of poll starts does not give.
    fn polls(&mut self, n: u64) -> Result<(), String> {
        let target = self.m.bus.port1_completed_polls().saturating_add(n);
        while self.m.bus.port1_completed_polls() < target {
            self.run_to_poll(u64::MAX)?;
        }
        Ok(())
    }

    /// `wait_until` for a synchronous step: the condition is read as each pad poll starts
    /// (and at once when the machine already stands on one), and the step ends on the poll
    /// that satisfied it, not at the end of the video frame around it. `timeout` counts ticks
    /// as always; a condition that never holds at a poll fails, with no last look between polls.
    fn wait_until_poll(
        &mut self,
        at: &At,
        cond: &Assert,
        timeout: u64,
        label: &str,
    ) -> Result<(), String> {
        let end = self.m.ticks.saturating_add(timeout);
        if self.m.is_at_poll() && self.eval_wait(cond, false).0 {
            return Ok(());
        }
        while self.run_to_poll(end)? {
            if self.eval_wait(cond, false).0 {
                return Ok(());
            }
        }
        let (_, detail) = self.eval_wait(cond, true);
        let msg = format!(
            "{}: {label} timed out after {timeout} ticks ({detail})",
            at.text
        );
        Err(self.freeze(at.name.clone(), label, msg))
    }

    fn wait_until(
        &mut self,
        at: &At,
        cond: &Assert,
        timeout: u64,
        label: &str,
    ) -> Result<(), String> {
        if poll_until(
            self,
            timeout,
            |run| run.eval_wait(cond, false).0,
            |run| run.tick(),
        )? {
            return Ok(());
        }
        let (_, detail) = self.eval_wait(cond, true);
        let msg = format!(
            "{}: {label} timed out after {timeout} ticks ({detail})",
            at.text
        );
        Err(self.freeze(at.name.clone(), label, msg))
    }

    /// Record a failure with the frame it froze on, and hand the message back as the error.
    fn freeze(&mut self, name: String, label: &str, msg: String) -> String {
        let cpu = self.m.display_image();
        let (hw, hw_skip) = match &self.hw {
            Some(renderer) => match renderer.capture(&self.m.bus, cpu.w, cpu.h) {
                Ok(frames) => (frames, None),
                Err(reason) => (Vec::new(), Some(reason.describe().to_string())),
            },
            None => (Vec::new(), None),
        };
        self.groups.push(Group {
            name,
            label: Some(label.into()),
            tick: self.m.ticks,
            capture: Some(Capture {
                comparison: crate::compare::Layout::default(),
                frame: None,
                strict: Vec::new(),
                cpu,
                golden: None,
                golden_error: None,
                hw,
                hw_skip,
            }),
            checks: vec![Check {
                name: label.into(),
                status: Status::Fail,
                detail: msg.clone(),
            }],
            wants_golden: false,
        });
        msg
    }

    fn eval_wait(&self, cond: &Assert, explain: bool) -> (bool, String) {
        match cond.kind.as_str() {
            "pixels" => self.eval_pixels(cond, &self.m.display_image()),
            "flat" | "not_flat" | "dark" | "not_dark" => self.eval_flat(cond, None),
            "expr" => self.eval_expr(cond, explain).unwrap_or_else(|e| (false, e)),
            _ => self.eval_ram(cond).unwrap_or_else(|e| (false, e)),
        }
    }

    /// `flat` / `not_flat`: how much of the frame one colour covers.
    fn eval_flat(&self, a: &Assert, frame: Option<&Img>) -> (bool, String) {
        let owned;
        let img = match frame {
            Some(i) => i,
            None => {
                owned = self.m.display_image();
                &owned
            }
        };
        if a.kind == "dark" || a.kind == "not_dark" {
            let level = a.max_level.unwrap_or(32);
            let f = img.dark_fraction(level);
            let dark = f >= a.min_dominant.unwrap_or(0.95);
            return (
                dark == (a.kind == "dark"),
                format!("{:.1}% of the frame is darker than {level}", f * 100.0),
            );
        }
        let f = img.dominant_fraction();
        let ok = if a.kind == "flat" {
            f >= a.min_dominant.unwrap_or(0.98)
        } else {
            f <= a.max_dominant.unwrap_or(0.98)
        };
        (
            ok,
            format!("most common colour covers {:.1}% of the frame", f * 100.0),
        )
    }

    fn eval_pixels(&self, a: &Assert, img: &Img) -> (bool, String) {
        let Some(col) = a.color else {
            return (false, "no colour".into());
        };
        let tol = a.color_tol.unwrap_or(24);
        let r = a.region.unwrap_or(Rect {
            x: 0,
            y: 0,
            w: img.w,
            h: img.h,
        });
        let mut n = 0u64;
        for y in r.y..(r.y + r.h).min(img.h) {
            for x in r.x..(r.x + r.w).min(img.w) {
                let p = img.px(x, y);
                if (0..3).all(|c| p[c].abs_diff(col[c]) <= tol) {
                    n += 1;
                }
            }
        }
        let ok = a.min_count.is_none_or(|m| n >= m) && a.max_count.is_none_or(|m| n <= m);
        (
            ok,
            format!(
                "{n} pixels of rgb({},{},{}) +-{tol} in {}x{} region at ({},{})",
                col[0], col[1], col[2], r.w, r.h, r.x, r.y
            ),
        )
    }

    fn checkpoint(&mut self, index: usize, step: &Step) {
        let name = step
            .checkpoint
            .clone()
            .unwrap_or_else(|| format!("step {}", index + 1));
        let mut checks = Vec::new();
        let mut capture = None;
        if step.checkpoint.is_some() {
            self.digest
                .checkpoint(&name, self.m.bus.ram(), self.m.bus.gpu.vram.words());
            let cpu = self.m.display_image();
            let golden_path = self.opts.golden_dir.join(format!("{name}.png"));
            let (golden, golden_error) = if golden_path.exists() {
                match Img::load_png(&golden_path) {
                    Ok(img) => (Some(img), None),
                    Err(e) => (None, Some(e)),
                }
            } else {
                (
                    None,
                    Some(format!("no golden frame at {}", golden_path.display())),
                )
            };
            let (hw, hw_skip) = match (&self.hw, step.no_matrix) {
                (Some(hw), false) => match hw.capture(&self.m.bus, cpu.w, cpu.h) {
                    Ok(frames) => (frames, None),
                    Err(skip) => (Vec::new(), Some(skip.describe().to_string())),
                },
                _ => (Vec::new(), None),
            };
            self.hw_captured |= !hw.is_empty();
            let cap = Capture {
                comparison: {
                    let mut layout = step.comparison.clone();
                    layout.two_d.extend(step.strict.iter().copied());
                    layout
                },
                frame: None,
                strict: step.strict.clone(),
                cpu,
                golden,
                golden_error,
                hw,
                hw_skip,
            };
            self.frame_checks(step, &cap, &mut checks);
            capture = Some(cap);
        }
        let cpu_ref = capture.as_ref().map(|c| &c.cpu);
        for a in &step.asserts {
            checks.push(self.eval_assert(a, cpu_ref, &step.mask));
        }
        if let Some(cap) = &capture {
            self.shots.insert(name.clone(), cap.cpu.clone());
        }
        if crate::trace::capture_checkpoint(
            &self.opts.trace_checkpoint,
            &name,
            checks.iter().any(|c| c.status.is_failure()),
        ) {
            if let Some(trace) = self.trace.as_mut() {
                match trace.save(
                    &self.opts.artifact_dir.join("../trace"),
                    index,
                    &name,
                    &self.m,
                    &self.opts.disc,
                    &self.opts.repo_root,
                    &self.opts.journey_path,
                    &self.syms,
                    &self.opts.trace_state,
                    self.journey,
                ) {
                    Ok(note) => self.notes.push(note),
                    Err(e) => self.notes.push(format!("trace unavailable: {e}")),
                }
            }
        }
        self.groups.push(Group {
            name,
            label: step.label.clone(),
            tick: self.m.ticks,
            capture,
            checks,
            wants_golden: step.checkpoint.is_some()
                && step.golden != Some(false)
                && step.golden_applies(&self.hardware),
        });
    }

    fn frame_checks(&self, step: &Step, cap: &Capture, checks: &mut Vec<Check>) {
        let exact = Tolerance::EXACT;
        if step.golden != Some(false) && !step.golden_applies(&self.hardware) {
            let listed = step.golden_on.as_deref().unwrap_or_default().join(", ");
            checks.push(Check {
                name: "golden".into(),
                status: Status::GoldenSkipped,
                detail: format!(
                    "golden_on = [{listed}] does not include the running hardware {}",
                    hardware_spec(&self.hardware)
                ),
            });
        } else if step.golden != Some(false) {
            let tol = step.tolerance.unwrap_or(exact);
            let check = match &cap.golden {
                None => Check {
                    name: "golden".into(),
                    status: Status::Fail,
                    detail: cap
                        .golden_error
                        .clone()
                        .unwrap_or_else(|| "no golden frame committed".into()),
                },
                Some(g) if (g.w, g.h) != (cap.cpu.w, cap.cpu.h) => Check {
                    name: "golden".into(),
                    status: Status::Fail,
                    detail: format!(
                        "size {}x{} but golden is {}x{}",
                        cap.cpu.w, cap.cpu.h, g.w, g.h
                    ),
                },
                Some(g) => {
                    let d = cap.cpu.diff(g, tol.channel, 1, &step.mask, None);
                    Check {
                        name: "golden".into(),
                        status: if d.within(tol) {
                            Status::Pass
                        } else {
                            Status::Fail
                        },
                        detail: d.describe(),
                    }
                }
            };
            checks.push(check);
        }
        if let Some(why) = &cap.hw_skip {
            checks.push(Check {
                name: "render matrix".into(),
                status: if self.opts.strict {
                    Status::Fail
                } else {
                    Status::Skip
                },
                detail: why.clone(),
            });
        }
        for (scale, frame) in &cap.hw {
            let compared = crate::compare::compare(&cap.cpu, frame, *scale, &cap.comparison);
            match compared {
                Err(error) => {
                    checks.push(Check {
                        name: format!("normalized HW{scale} comparison"),
                        status: Status::Fail,
                        detail: error,
                    });
                    continue;
                }
                Ok(d) => checks.push(Check {
                    name: format!("normalized HW{scale} comparison"),
                    status: if !d.has_differences() {
                        Status::Pass
                    } else {
                        Status::Fail
                    },
                    detail: d.description(),
                }),
            }
            // Strict 2D regions never gain spatial/channel/fraction forgiveness.
            for r in &step.strict {
                let d = crate::compare::normalize(frame).diff(
                    &crate::compare::normalize(&cap.cpu).enlarge(*scale),
                    0,
                    *scale,
                    &[],
                    Some(std::slice::from_ref(r)),
                );
                checks.push(Check {
                    name: format!("strict ({},{} {}x{}) @{scale}x", r.x, r.y, r.w, r.h),
                    status: if d.differing == 0 {
                        Status::Pass
                    } else {
                        Status::Fail
                    },
                    detail: d.describe(),
                });
            }
        }
    }

    fn eval_assert(&self, a: &Assert, frame: Option<&Img>, mask: &[Rect]) -> Check {
        if a.kind == "ram" {
            return checked_assert(ram_name(a), self.eval_ram(a), a);
        }
        if a.kind == "expr" {
            let name = format!("expr {}", a.expr.as_deref().unwrap_or("?"));
            return checked_assert(name, self.eval_expr(a, true), a);
        }
        let (name, ok, detail) = match a.kind.as_str() {
            "card_writes" => {
                let count = self
                    .m
                    .bus
                    .port1_memcard_recent_events()
                    .iter()
                    .filter(|e| {
                        e.command == 0x57
                            && e.kind == emulator_core::pad::MemcardEventKind::End
                            && e.status == 0x47
                    })
                    .count() as u64;
                ("completed card sectors".into(), count >= a.min_count.unwrap_or(1), format!("{count} successful sector commits in recent protocol events; guest save success requires RAM assertions"))
            }
            "card_unchanged" => {
                let now = crate::card::bytes(&self.m.bus).unwrap_or_default();
                (
                    "card unchanged since boot".into(),
                    !now.is_empty() && now == self.initial_card,
                    format!(
                        "SHA256 {} (initial {})",
                        crate::card::hash(&now),
                        crate::card::hash(&self.initial_card)
                    ),
                )
            }
            "card_irq_ack" => {
                let count = self
                    .m
                    .card_observer
                    .as_ref()
                    .map(|o| o.overlap_count)
                    .unwrap_or(0);
                (
                    "IRQ spans entire card ACK pulse".into(),
                    count >= a.min_count.unwrap_or(1),
                    format!("{count} observed complete overlaps; cycle spans in report notes"),
                )
            }
            "presenting" => {
                let window = a.window.unwrap_or(120);
                let need = a.min_changes.unwrap_or(10);
                let recent = self.m.recent(window);
                let n = recent.iter().filter(|t| t.flipped || t.changed).count() as u64;
                let flips = recent.iter().filter(|t| t.flipped).count();
                (
                    format!("presenting (>= {need} of last {window} ticks)"),
                    n >= need,
                    format!(
                        "{n} ticks showed a new frame ({flips} buffer flips) in the last {} ticks",
                        recent.len()
                    ),
                )
            }
            "pixels" => {
                let owned;
                let img = match frame {
                    Some(i) => i,
                    None => {
                        owned = self.m.display_image();
                        &owned
                    }
                };
                let (ok, detail) = self.eval_pixels(a, img);
                let col = a.color.unwrap_or([0; 3]);
                let want = match (a.min_count, a.max_count) {
                    (Some(lo), Some(hi)) => format!("{lo}..={hi}"),
                    (Some(lo), None) => format!(">= {lo}"),
                    (None, Some(hi)) => format!("<= {hi}"),
                    (None, None) => String::new(),
                };
                (
                    format!("pixels rgb({},{},{}) {want}", col[0], col[1], col[2]),
                    ok,
                    detail,
                )
            }
            "frame_diff" => {
                let owned;
                let now = match frame {
                    Some(i) => i,
                    None => {
                        owned = self.m.display_image();
                        &owned
                    }
                };
                let from = a.from.as_deref().unwrap_or("");
                let (ok, detail) = match self.shots.get(from) {
                    None => (false, format!("no frame captured for checkpoint `{from}`")),
                    Some(then) if (then.w, then.h) != (now.w, now.h) => {
                        (false, format!("frame size changed since `{from}`"))
                    }
                    Some(then) => {
                        let region = a.region.map(|r| vec![r]);
                        let d =
                            now.diff(then, a.color_tol.unwrap_or(16), 1, mask, region.as_deref());
                        let f = d.fraction();
                        let ok = a.min_changed.is_none_or(|m| f >= m)
                            && a.max_changed.is_none_or(|m| f <= m);
                        (
                            ok,
                            format!(
                                "{:.2}% of pixels differ from `{from}` ({} of {})",
                                f * 100.0,
                                d.differing,
                                d.compared
                            ),
                        )
                    }
                };
                let want = match (a.min_changed, a.max_changed) {
                    (Some(lo), Some(hi)) => format!("{:.1}%..={:.1}%", lo * 100.0, hi * 100.0),
                    (Some(lo), None) => format!(">= {:.1}%", lo * 100.0),
                    (None, Some(hi)) => format!("<= {:.1}%", hi * 100.0),
                    (None, None) => String::new(),
                };
                (format!("frame differs from `{from}` by {want}"), ok, detail)
            }
            "not_flat" => {
                let (ok, detail) = self.eval_flat(a, frame);
                let max = a.max_dominant.unwrap_or(0.98);
                (
                    format!("screen not one colour (<= {:.0}%)", max * 100.0),
                    ok,
                    detail,
                )
            }
            "dark" | "not_dark" => {
                let (ok, detail) = self.eval_flat(a, frame);
                let not = if a.kind == "dark" { "" } else { "not " };
                (
                    format!(
                        "screen {not}dark ({:.0}% under {})",
                        a.min_dominant.unwrap_or(0.95) * 100.0,
                        a.max_level.unwrap_or(32)
                    ),
                    ok,
                    detail,
                )
            }
            "flat" => {
                let (ok, detail) = self.eval_flat(a, frame);
                let min = a.min_dominant.unwrap_or(0.98);
                (
                    format!("screen one colour (>= {:.0}%)", min * 100.0),
                    ok,
                    detail,
                )
            }
            "pc_not_stuck" => {
                let window = a.window.unwrap_or(120);
                let need = a.min_distinct.unwrap_or(24);
                let n = self.m.distinct_pc_lines(window) as u64;
                (
                    format!("pc not stuck (>= {need} code lines over {window} ticks)"),
                    n >= need,
                    format!("{n} distinct 16-byte code lines sampled"),
                )
            }
            "audio" => {
                let window = a.window.unwrap_or(120);
                let need = a.min_peak.unwrap_or(64);
                let peak = self
                    .m
                    .recent(window)
                    .iter()
                    .map(|t| t.audio_peak)
                    .max()
                    .unwrap_or(0);
                (
                    format!("audio not silent (peak >= {need} over {window} ticks)"),
                    peak >= need,
                    format!("peak sample {peak}"),
                )
            }
            "spu_kon" => {
                let lo = a.voice.unwrap_or(0);
                let hi = a.voice_hi.unwrap_or(lo);
                let window = a.window.unwrap_or(u64::MAX);
                let from = self.m.ticks.saturating_sub(window);
                let n = self
                    .m
                    .kon_events
                    .iter()
                    .filter(|(t, v, start, ..)| {
                        (lo..=hi).contains(v) && *t >= from && a.addr.is_none_or(|ad| ad == *start)
                    })
                    .count() as u64;
                let ok = a.min_count.is_none_or(|m| n >= m) && a.max_count.is_none_or(|m| n <= m);
                (
                    format!(
                        "spu voices {lo}..={hi} key-ons{}",
                        a.addr.map(|ad| format!(" at {ad:#x}")).unwrap_or_default()
                    ),
                    ok,
                    format!("{n} key-on(s)"),
                )
            }
            other => (other.to_string(), false, "unknown assert kind".into()),
        };
        checked_assert(name, Ok((ok, detail)), a)
    }

    /// Evaluate an `expr` assert. The detail gives the value and the first reads behind it.
    fn eval_expr(&self, a: &Assert, explain: bool) -> Result<(bool, String), String> {
        let source = a.expr.as_deref().ok_or("expr assert has no `expr`")?;
        let mut cache = self.exprs.borrow_mut();
        if !cache.contains_key(source) {
            let bound = crate::expr::Expr::parse(source).and_then(|e| {
                e.bind(|name| {
                    self.syms.resolve(name).map_err(|mut msg| {
                        if self.syms.is_empty() {
                            msg.push_str(
                                " (no symbol file loaded; give the journey `symbols` or `addr`)",
                            );
                        }
                        msg
                    })
                })
            });
            cache.insert(source.to_string(), bound);
        }
        let program = match cache.get(source) {
            Some(Ok(program)) => program,
            Some(Err(e)) => return Err(e.clone()),
            None => return Err("expr was not compiled".into()),
        };
        if !explain {
            let value = program.eval(&self.m)?;
            return Ok((value != 0, String::new()));
        }
        let (value, reads) = program.eval_traced(&self.m);
        let value = value?;
        let reads = program.describe_reads(&reads);
        Ok((
            value != 0,
            if reads.is_empty() {
                format!("value = {value}")
            } else {
                format!("value = {value} (reads: {reads})")
            },
        ))
    }

    /// Evaluate a `ram` assert. The detail names the actual values.
    fn eval_ram(&self, a: &Assert) -> Result<(bool, String), String> {
        let base = match (&a.sym, a.addr) {
            (Some(sym), _) => match self.syms.resolve(sym) {
                Ok(addr) => addr,
                Err(e) => {
                    let mut msg = e;
                    if self.syms.is_empty() {
                        msg.push_str(
                            " (no symbol file loaded; give the journey `symbols` or `addr`)",
                        );
                    }
                    return Err(msg);
                }
            },
            (None, Some(addr)) => addr,
            (None, None) => return Err("ram assert has neither sym nor addr".into()),
        };
        let size = usize::from(a.size.unwrap_or(4));
        let op = a.op.as_deref().unwrap_or("eq");
        let each = a.each.map(|e| (e.count.max(1), e.stride)).unwrap_or((1, 0));
        let mut values = Vec::new();
        for i in 0..each.0 {
            let addr =
                (i64::from(base) + a.offset.unwrap_or(0) + i64::from(i) * i64::from(each.1)) as u32;
            let Some(bytes) = self.m.ram_bytes(addr, size) else {
                return Err(format!("{addr:#010x} is not main RAM"));
            };
            let raw = match size {
                1 => {
                    i64::from(bytes[0])
                        - if a.signed && bytes[0] >= 0x80 {
                            0x100
                        } else {
                            0
                        }
                }
                2 => {
                    let v = u16::from_le_bytes([bytes[0], bytes[1]]);
                    i64::from(v) - if a.signed && v >= 0x8000 { 0x1_0000 } else { 0 }
                }
                _ => {
                    let v = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                    if a.signed {
                        i64::from(v as i32)
                    } else {
                        i64::from(v)
                    }
                }
            };
            values.push((addr, raw));
        }
        let want = a.value.unwrap_or(0);
        let hi = a.value_hi.unwrap_or(want);
        let holds = |v: i64| match op {
            "eq" => v == want,
            "ne" => v != want,
            "lt" => v < want,
            "le" => v <= want,
            "gt" => v > want,
            "ge" => v >= want,
            "between" => v >= want && v <= hi,
            "zero" => v == 0,
            "nonzero" => v != 0,
            _ => false,
        };
        let ok = values.iter().all(|(_, v)| holds(*v));
        let shown: Vec<String> = values
            .iter()
            .take(12)
            .map(|(addr, v)| {
                if values.len() == 1 {
                    format!("{v} (@{addr:#010x})")
                } else {
                    format!("{v}")
                }
            })
            .collect();
        let more = if values.len() > 12 { ", ..." } else { "" };
        Ok((
            ok,
            format!(
                "value{} = [{}{more}]",
                if values.len() > 1 { "s" } else { "" },
                shown.join(", ")
            ),
        ))
    }
}

// Release the pad even when a condition times out or emulation stops with an error.
fn with_pad_release<S, T>(
    state: &mut S,
    run: impl FnOnce(&mut S) -> Result<T, String>,
    release: impl FnOnce(&mut S),
) -> Result<T, String> {
    let result = run(state);
    release(state);
    result
}

// Check before the first tick and once after the final allowed tick.
fn poll_until<S>(
    state: &mut S,
    timeout: u64,
    mut ready: impl FnMut(&mut S) -> bool,
    mut tick: impl FnMut(&mut S) -> Result<(), String>,
) -> Result<bool, String> {
    for _ in 0..timeout {
        if ready(state) {
            return Ok(true);
        }
        tick(state)?;
    }
    Ok(ready(state))
}

fn ram_name(a: &Assert) -> String {
    let target = match (&a.sym, a.addr) {
        (Some(s), _) => s.clone(),
        (None, Some(addr)) => format!("{addr:#010x}"),
        _ => "?".into(),
    };
    let off = a.offset.map(|o| format!("+{o:#x}")).unwrap_or_default();
    let op = a.op.as_deref().unwrap_or("eq");
    let rhs = match op {
        "zero" | "nonzero" => String::new(),
        "between" => format!(" {}..={}", a.value.unwrap_or(0), a.value_hi.unwrap_or(0)),
        _ => format!(" {}", a.value.unwrap_or(0)),
    };
    let each = a
        .each
        .map(|e| format!(" for each of {} (stride {:#x})", e.count, e.stride))
        .unwrap_or_default();
    format!("ram {target}{off} {op}{rhs}{each}")
}

#[cfg(test)]
mod tests {
    use super::*;

    use emulator_core::input_tape::{tape_to_csv, write_tape_poll_bound, PadSample, TapeClock};

    use crate::machine::tape_sample;

    fn journey(toml_text: &str) -> Journey {
        let journey: Journey = toml::from_str(toml_text).unwrap();
        journey.validate().unwrap();
        journey
    }

    #[test]
    fn rebased_tape_uses_current_poll_and_consumes_every_sample() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("route.pxtape");
        let samples = [
            PadSample::from_buttons(1),
            PadSample::from_buttons(2),
            PadSample::from_buttons(4),
        ];
        write_tape_poll_bound(&file, &samples, 4).unwrap();
        let original = std::fs::read(&file).unwrap();

        let (absolute, absolute_note) = load_step_tape(&file, "route.pxtape", false, 100).unwrap();
        assert_eq!(absolute.start_poll, 4);
        assert_eq!(tape_end(&absolute).unwrap(), 7);
        assert!(100 >= tape_end(&absolute).unwrap());
        assert!(absolute_note.contains("recorded_start_poll 4 effective_start_poll 4 samples 3"));

        let (rebased, note) = load_step_tape(&file, "route.pxtape", true, 100).unwrap();
        assert_eq!(rebased.start_poll, 100);
        assert_eq!(tape_end(&rebased).unwrap(), 103);
        assert_eq!(tape_sample(&rebased, 99), None);
        for (poll, expected) in [(100, 1), (101, 2), (102, 4)] {
            assert_eq!(tape_sample(&rebased, poll).unwrap().buttons, expected);
            assert!(poll < tape_end(&rebased).unwrap());
        }
        assert_eq!(tape_sample(&rebased, 103).unwrap().buttons, 4);
        assert!(103 >= tape_end(&rebased).unwrap());
        assert!(
            note.contains("recorded_start_poll 4 effective_start_poll 100 samples 3 end_poll 103")
        );
        assert!(note.contains(&crate::card::hash(&original)));
        assert_eq!(std::fs::read(&file).unwrap(), original);
    }

    #[test]
    fn tape_loader_rejects_invalid_clock_empty_and_poll_overflow() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("route.pxtape");
        assert!(load_step_tape(&file, "route", true, 1).is_err());
        let sample = [PadSample::from_buttons(1), PadSample::from_buttons(2)];
        let frame = tape_to_csv(&sample, TapeClock::VideoFrame, 0, None);
        std::fs::write(&file, frame).unwrap();
        assert!(load_step_tape(&file, "route", true, 1)
            .unwrap_err()
            .contains("poll-bound"));
        let empty = tape_to_csv(&[], TapeClock::PadPoll, 0, None);
        std::fs::write(&file, empty).unwrap();
        assert!(load_step_tape(&file, "route", false, 1)
            .unwrap_err()
            .contains("nonempty"));
        let valid = tape_to_csv(&sample, TapeClock::PadPoll, 1, None);
        std::fs::write(&file, valid).unwrap();
        assert!(load_step_tape(&file, "route", true, u64::MAX - 1)
            .unwrap_err()
            .contains("overflow"));
        let absolute_overflow = tape_to_csv(&sample, TapeClock::PadPoll, u64::MAX, None);
        std::fs::write(&file, absolute_overflow).unwrap();
        assert!(load_step_tape(&file, "route", false, 0)
            .unwrap_err()
            .contains("overflow"));
    }

    #[test]
    fn expired_tape_cannot_complete_a_pending_power_cut() {
        for polls in [2, 3, 100] {
            assert!(!replay_complete(Some(2), polls, true, false, false));
        }
        assert!(replay_complete(Some(2), 2, false, false, false));
        assert!(replay_complete(Some(2), 2, true, true, false));
        assert!(replay_complete(None, 2, true, false, true));
        assert!(!replay_complete(None, 2, true, false, false));
    }

    fn run_options(golden_dir: &Path) -> RunOptions {
        RunOptions {
            disc: PathBuf::new(),
            repo_root: PathBuf::new(),
            golden_dir: golden_dir.to_path_buf(),
            use_hw: false,
            scales: None,
            verbose: false,
            strict: false,
            trace_failures: false,
            trace_state: Vec::new(),
            trace_checkpoint: Vec::new(),
            tick_log: None,
            tick_log_ram: Vec::new(),
            tick_log_polls: false,
            fetch_trace: None,
            audit_pad: false,
            conformance: Vec::new(),
            journey_path: PathBuf::new(),
            artifact_dir: PathBuf::new(),
        }
    }

    /// Run the only checkpoint of `toml_text` on `hardware`, with the word 7 at RAM 0x1000
    /// and no golden on disk, and return the checks it produced.
    fn checkpoint_checks(toml_text: &str, hardware: &str) -> Vec<Check> {
        use emulator_core::{Bus, Cpu};
        let j = journey(toml_text);
        let dir = tempfile::tempdir().unwrap();
        let opts = run_options(dir.path());
        let mut bus = Bus::new_without_bios();
        bus.write32(0x1000, 7);
        let mut run = Run {
            journey: &j,
            opts: &opts,
            hardware: emulator_core::HardwareTarget::from_spec(hardware).unwrap(),
            m: Machine::new(Cpu::new(), bus, false),
            hw: None,
            syms: Symbols::default(),
            trace: None,
            groups: Vec::new(),
            shots: Default::default(),
            initial_card: Vec::new(),
            cards: Vec::new(),
            notes: Vec::new(),
            exprs: Default::default(),
            deadlines: Deadlines::new(),
            expired: None,
            loops: Vec::new(),
            digest: Default::default(),
            hw_captured: false,
            room: None,
            retries: Vec::new(),
        };
        run.checkpoint(0, &j.steps[0]);
        run.groups.remove(0).checks
    }

    fn status_of(checks: &[Check], name: &str) -> Vec<Status> {
        checks
            .iter()
            .filter(|c| c.name.starts_with(name))
            .map(|c| c.status)
            .collect()
    }

    const FILTERED: &str =
        "name = 'g'\n[[step]]\ncheckpoint = 'c'\ngolden_on = ['real', 'mister']\n\
                            [[step.assert]]\nkind = 'ram'\naddr = 0x1000\nop = 'eq'\nvalue = 7\n";

    #[test]
    fn a_filtered_golden_is_skipped_by_name_and_the_asserts_still_run() {
        let checks = checkpoint_checks(FILTERED, "mister,gpu-irq=never");
        assert_eq!(status_of(&checks, "golden"), [Status::GoldenSkipped]);
        let skip = checks.iter().find(|c| c.name == "golden").unwrap();
        assert!(
            skip.detail.contains("mister,gpu-irq=never"),
            "{}",
            skip.detail
        );
        // The state assert ran, and passed.
        assert_eq!(status_of(&checks, "ram"), [Status::Pass]);
    }

    #[test]
    fn a_listed_model_still_compares_the_golden() {
        // No golden file on disk: the compare ran and failed, it was not skipped.
        for hardware in ["real", "mister"] {
            let checks = checkpoint_checks(FILTERED, hardware);
            assert_eq!(status_of(&checks, "golden"), [Status::Fail], "{hardware}");
        }
        // Without the field, every model compares.
        let plain = FILTERED.replace("golden_on = ['real', 'mister']\n", "");
        let checks = checkpoint_checks(&plain, "mister,gpu-irq=never");
        assert_eq!(status_of(&checks, "golden"), [Status::Fail]);
    }

    #[test]
    fn a_failing_state_assert_in_a_filtered_step_still_fails() {
        let bad = FILTERED.replace("value = 7", "value = 8");
        let checks = checkpoint_checks(&bad, "mister,gpu-irq=never");
        assert_eq!(status_of(&checks, "golden"), [Status::GoldenSkipped]);
        assert_eq!(status_of(&checks, "ram"), [Status::Fail]);
        assert!(checks.iter().any(|c| c.status.is_failure()));
    }

    #[test]
    fn a_skip_is_counted_apart_and_never_a_pass() {
        let checks = checkpoint_checks(FILTERED, "mister,gpu-irq=never");
        let result = JourneyResult {
            name: "g".into(),
            title: "g".into(),
            disc: PathBuf::new(),
            disc_id: "-".into(),
            groups: vec![Group {
                name: "c".into(),
                label: None,
                tick: 0,
                capture: None,
                checks,
                wants_golden: false,
            }],
            abort: None,
            ticks: 0,
            emu_secs: 0.0,
            wall: Duration::ZERO,
            hw_adapter: None,
            notes: Vec::new(),
            cards: Vec::new(),
            gp0_irq_commands: Some(0),
            conformance: Some(Vec::new()),
            cd_acknowledges: None,
            mdec_commands: None,
            receipt: crate::receipt::State::Off,
            facts: Default::default(),
        };
        assert!(result.passed());
        assert_eq!(result.count(Status::Pass), 1);
        assert!(
            result
                .summary()
                .contains("2 checks: 1 pass, 0 fail, 1 golden skipped (hardware)"),
            "{}",
            result.summary()
        );
        // A result with a skipped golden stands for no other model.
        assert!(!crate::receipt::model_equivalent(&result));
    }

    #[test]
    fn conformance_hits_print_and_fail_only_when_asked() {
        use emulator_core::conformance::{Finding, Report};
        let mut syms = Symbols::default();
        syms.insert("psx_io::cd::ack_irq", 0x8001_0000);
        syms.insert("psx_io::cd::other", 0x8001_0100);
        let report = Report::new(
            vec![
                Finding::new(Rule::CdAckPartial, 12, Some(0x8001_0018)),
                Finding::new(Rule::CdAckWithParamReset, 0, None),
                Finding::new(Rule::GpuIrqCommand, 1, None),
            ],
            40,
        );
        let hits = conformance_hits(&report, &syms);
        assert_eq!(hits.len(), 2);
        let mut result = aborted_for_test();
        result.conformance = Some(hits.clone());
        let line = result.conformance_line(&[]).expect("hits always print");
        assert_eq!(
            line,
            "CONFORMANCE fx cd-ack-partial=12 first at 0x80010018 (psx_io::cd::ack_irq+0x18); \
             gpu-irq-command=1 first at unknown pc"
        );
        assert_eq!(result.cd_ack_hits(), Some(12));
        let failed = |group: &Group| -> Vec<String> {
            group
                .checks
                .iter()
                .filter(|c| c.status.is_failure())
                .map(|c| c.name.clone())
                .collect()
        };
        let all = conformance_group(&hits, &Rule::ALL, 5);
        assert_eq!(failed(&all), ["cd-ack-partial", "gpu-irq-command"]);
        result.conformance = Some(Vec::new());
        assert_eq!(result.conformance_line(&[]), None);
        assert_eq!(
            result.conformance_line(&Rule::ALL).as_deref(),
            Some("CONFORMANCE fx clean")
        );
        assert!(conformance_group(&[], &Rule::ALL, 5)
            .checks
            .iter()
            .all(|c| c.status == Status::Pass));
    }

    #[test]
    fn conformance_enforces_only_the_selected_rules_and_still_reports_the_rest() {
        let cd = parse_conformance("cd-ack-partial,cd-ack-param-reset").unwrap();
        assert_eq!(cd, [Rule::CdAckPartial, Rule::CdAckWithParamReset]);
        let hits = vec![
            ConformanceHit {
                rule: Rule::CdAckPartial,
                hits: 2,
                first_pc: Some(0x8001_0000),
                symbol: None,
            },
            ConformanceHit {
                rule: Rule::GpuIrqCommand,
                hits: 7,
                first_pc: Some(0x8002_0000),
                symbol: None,
            },
        ];
        let group = conformance_group(&hits, &cd, 5);
        let status = |id: &str| group.checks.iter().find(|c| c.name == id).unwrap().status;
        assert_eq!(status("cd-ack-partial"), Status::Fail);
        assert_eq!(status("cd-ack-param-reset"), Status::Pass);
        assert_eq!(status("gpu-irq-command"), Status::Skip);
        let mut result = aborted_for_test();
        result.conformance = Some(hits.clone());
        let line = result.conformance_line(&cd).unwrap();
        assert!(
            line.contains("cd-ack-partial=2 first at 0x80010000;"),
            "{line}"
        );
        assert!(
            line.ends_with("gpu-irq-command=7 first at 0x80020000 [not enforced]"),
            "{line}"
        );
        // Only the GPU rule broken and only CD rules enforced: the journey passes, the line says so.
        let gpu_only = &hits[1..];
        assert!(conformance_group(gpu_only, &cd, 5)
            .checks
            .iter()
            .all(|c| !c.status.is_failure()));
    }

    #[test]
    fn conformance_selection_parses_all_lists_and_rejects_unknown_ids() {
        assert_eq!(parse_conformance("all").unwrap(), Rule::ALL);
        assert_eq!(
            parse_conformance("gpu-irq-command, cd-ack-partial,cd-ack-partial").unwrap(),
            [Rule::CdAckPartial, Rule::GpuIrqCommand]
        );
        let e = parse_conformance("cd-ack-partial,cd-ack").unwrap_err();
        assert!(
            e.contains("unknown rule `cd-ack`") && e.contains("gpu-irq-command"),
            "{e}"
        );
        assert!(parse_conformance("").is_err());
        assert!(parse_conformance("cd-ack-partial,").is_err());
    }

    fn aborted_for_test() -> JourneyResult {
        JourneyResult {
            name: "fx".into(),
            title: "fx".into(),
            disc: PathBuf::new(),
            disc_id: String::new(),
            groups: Vec::new(),
            abort: None,
            ticks: 0,
            emu_secs: 0.0,
            wall: Duration::ZERO,
            hw_adapter: None,
            notes: Vec::new(),
            cards: Vec::new(),
            gp0_irq_commands: Some(0),
            conformance: None,
            cd_acknowledges: None,
            mdec_commands: None,
            receipt: crate::receipt::State::Off,
            facts: Default::default(),
        }
    }

    /// The summary line names an overriding pad between the journey name and the check count,
    /// and stays as before without one (the harness parses both).
    #[test]
    fn summary_names_the_pad_override() {
        let mut r = aborted_for_test();
        r.name = "carousel".into();
        let plain = r.summary();
        assert!(
            plain.starts_with("PASS carousel       0 checks: "),
            "{plain}"
        );
        r.facts.pad_override = Some(crate::journey::PadMode::Digital);
        let line = r.summary();
        assert!(
            line.starts_with("PASS carousel       pad=digital 0 checks: "),
            "{line}"
        );
        assert_eq!(
            line.split_once(" | ").unwrap().1,
            plain.split_once(" | ").unwrap().1
        );
    }

    #[test]
    fn release_requires_a_complete_render_matrix() {
        let j = journey("name = 'gate'\n[[step]]\ncheckpoint = 'menu'\n");
        assert!(release_requirements(&j, &[1, 3], true).is_ok());
        assert!(release_requirements(&j, &[1], true)
            .unwrap_err()
            .contains("scales 1 and 3"));
        assert!(release_requirements(&j, &[1, 3], false).is_err());

        let no_checkpoint = journey("name = 'gate'\n[[step]]\nwait = 1\n");
        assert!(release_requirements(&no_checkpoint, &[1, 3], true)
            .unwrap_err()
            .contains("checkpoint"));
        let skipped = journey("name = 'gate'\n[[step]]\ncheckpoint = 'menu'\nno_matrix = true\n");
        assert!(release_requirements(&skipped, &[1, 3], true)
            .unwrap_err()
            .contains("every checkpoint"));
    }

    #[test]
    fn expected_failure_cannot_hide_setup_errors_or_stale_markers() {
        let a = Assert {
            kind: "ram".into(),
            expect_fail: true,
            ..Default::default()
        };
        let unresolved_symbol = Symbols::default()
            .resolve("missing")
            .map(|_| (true, String::new()));
        assert_eq!(
            checked_assert("ram".into(), unresolved_symbol, &a).status,
            Status::Fail
        );
        assert_eq!(
            checked_assert("ram".into(), Err("invalid RAM address".into()), &a).status,
            Status::Fail
        );
        assert_eq!(
            checked_assert("ram".into(), Ok((false, "wrong value".into())), &a).status,
            Status::XFail
        );
        assert_eq!(
            checked_assert("ram".into(), Ok((true, "right value".into())), &a).status,
            Status::XPass
        );
        assert!(Status::XPass.is_failure());
    }

    #[test]
    fn disc_id_is_a_content_hash() {
        let dir = tempfile::tempdir().unwrap();
        let disc = dir.path().join("tiny.bin");
        std::fs::write(&disc, "abc").unwrap();
        assert_eq!(disc_id(&disc), "ba7816bf8f01");
    }

    #[test]
    fn bounded_hold_checks_initial_and_final_state_then_releases() {
        #[derive(Default)]
        struct PadState {
            ticks: u64,
            held: bool,
            released: bool,
        }
        let mut state = PadState {
            held: true,
            ..Default::default()
        };
        let result = with_pad_release(
            &mut state,
            |s| {
                poll_until(
                    s,
                    4,
                    |s| s.ticks == 2,
                    |s| {
                        s.ticks += 1;
                        Ok(())
                    },
                )
            },
            |s| {
                s.held = false;
                s.released = true;
            },
        );
        assert_eq!(result, Ok(true));
        assert_eq!(state.ticks, 2);
        assert!(!state.held && state.released);

        let mut at_start = PadState {
            held: true,
            ..Default::default()
        };
        let result = with_pad_release(
            &mut at_start,
            |s| {
                poll_until(
                    s,
                    4,
                    |_| true,
                    |s| {
                        s.ticks += 1;
                        Ok(())
                    },
                )
            },
            |s| {
                s.held = false;
                s.released = true;
            },
        );
        assert_eq!(result, Ok(true));
        assert_eq!(at_start.ticks, 0);
        assert!(!at_start.held && at_start.released);

        let mut at_final_tick = PadState {
            held: true,
            ..Default::default()
        };
        let result = with_pad_release(
            &mut at_final_tick,
            |s| {
                poll_until(
                    s,
                    3,
                    |s| s.ticks == 3,
                    |s| {
                        s.ticks += 1;
                        Ok(())
                    },
                )
            },
            |s| {
                s.held = false;
                s.released = true;
            },
        );
        assert_eq!(result, Ok(true));
        assert_eq!(at_final_tick.ticks, 3);
        assert!(!at_final_tick.held && at_final_tick.released);
    }

    #[test]
    fn bounded_hold_releases_on_timeout_and_guest_error() {
        #[derive(Default)]
        struct PadState {
            ticks: u64,
            held: bool,
            released: bool,
        }
        let mut timeout = PadState {
            held: true,
            ..Default::default()
        };
        let result = with_pad_release(
            &mut timeout,
            |s| {
                poll_until(
                    s,
                    3,
                    |_| false,
                    |s| {
                        s.ticks += 1;
                        Ok(())
                    },
                )
            },
            |s| {
                s.held = false;
                s.released = true;
            },
        );
        assert_eq!(result, Ok(false));
        assert_eq!(timeout.ticks, 3);
        assert!(!timeout.held && timeout.released);

        let mut fault = PadState {
            held: true,
            ..Default::default()
        };
        let result = with_pad_release(
            &mut fault,
            |s| {
                poll_until(
                    s,
                    3,
                    |_| false,
                    |s| {
                        s.ticks += 1;
                        Err("guest fault".into())
                    },
                )
            },
            |s| {
                s.held = false;
                s.released = true;
            },
        );
        assert_eq!(result, Err("guest fault".into()));
        assert_eq!(fault.ticks, 1);
        assert!(!fault.held && fault.released);

        let mut max_ticks = PadState {
            held: true,
            ..Default::default()
        };
        let result = with_pad_release(
            &mut max_ticks,
            |s| {
                poll_until(
                    s,
                    3,
                    |_| false,
                    |s| {
                        if s.ticks == 1 {
                            return Err("journey exceeded max_ticks".into());
                        }
                        s.ticks += 1;
                        Ok(())
                    },
                )
            },
            |s| {
                s.held = false;
                s.released = true;
            },
        );
        assert_eq!(result, Err("journey exceeded max_ticks".into()));
        assert_eq!(max_ticks.ticks, 1);
        assert!(!max_ticks.held && max_ticks.released);
    }

    /// A stand-in for the machine: `tick` advances a clock and refuses once a loop's limit is
    /// reached, as `Run::tick` does.
    #[derive(Default)]
    struct Clock {
        ticks: u64,
        deadlines: Deadlines,
        expired: Option<usize>,
        /// Value `until` looks at.
        done: u64,
    }

    impl Clock {
        fn new() -> Clock {
            Clock::default()
        }

        fn tick(&mut self) -> Result<(), String> {
            if let Some(frame) = self.deadlines.expired(self.ticks) {
                self.expired = Some(frame);
                return Err("limit".into());
            }
            self.ticks += 1;
            Ok(())
        }

        /// A loop like `Run::composite`: `until` is `done >= target`, each iteration runs `body`.
        fn run_loop(
            &mut self,
            target: u64,
            max_iter: u64,
            timeout: u64,
            mut body: impl FnMut(&mut Clock, u64) -> Result<(), String>,
        ) -> LoopEnd {
            let depth = self.deadlines.frames.len();
            self.deadlines.push(self.ticks + timeout);
            let end = drive_loop(
                self,
                max_iter,
                |c| c.done >= target,
                |c, i| body(c, i),
                |c| c.expired == Some(depth),
            );
            self.deadlines.pop();
            if matches!(end, LoopEnd::TimedOut(_)) {
                self.expired = None;
            }
            end
        }
    }

    #[test]
    fn a_loop_whose_condition_already_holds_runs_zero_times() {
        let mut c = Clock::new();
        c.done = 5;
        let end = c.run_loop(5, 3, 100, |c, _| c.tick());
        assert_eq!(end, LoopEnd::Held(0));
        assert_eq!(c.ticks, 0);
    }

    #[test]
    fn a_loop_runs_until_the_condition_holds() {
        let mut c = Clock::new();
        let end = c.run_loop(4, 10, 1000, |c, _| {
            c.done += 1;
            c.tick()
        });
        assert_eq!(end, LoopEnd::Held(4));
        assert_eq!(c.ticks, 4);
    }

    #[test]
    fn the_condition_is_checked_after_the_last_allowed_iteration() {
        let mut c = Clock::new();
        let end = c.run_loop(3, 3, 1000, |c, _| {
            c.done += 1;
            Ok(())
        });
        assert_eq!(end, LoopEnd::Held(3));
    }

    #[test]
    fn a_condition_still_false_after_max_iter_stops_the_loop() {
        let mut c = Clock::new();
        let end = c.run_loop(100, 3, 1000, |c, _| c.tick());
        assert_eq!(end, LoopEnd::MaxIter(3));
        assert_eq!(c.ticks, 3);
    }

    #[test]
    fn a_failing_body_ends_the_loop_with_its_message() {
        let mut c = Clock::new();
        let end = c.run_loop(100, 10, 1000, |c, i| {
            c.tick()?;
            if i == 2 {
                Err("step 1 wait_until timed out".into())
            } else {
                Ok(())
            }
        });
        assert_eq!(
            end,
            LoopEnd::Failed(2, "step 1 wait_until timed out".into())
        );
    }

    #[test]
    fn the_timeout_counts_ticks_and_stops_the_body_mid_iteration() {
        let mut c = Clock::new();
        // Iterations of 5 ticks against a limit of 12: the third iteration is cut at tick 12.
        let end = c.run_loop(100, 100, 12, |c, _| {
            for _ in 0..5 {
                c.tick()?;
            }
            Ok(())
        });
        assert_eq!(end, LoopEnd::TimedOut(3));
        assert_eq!(c.ticks, 12);
        assert!(c.deadlines.frames.is_empty());
        assert_eq!(c.deadlines.soonest, u64::MAX);
    }

    #[test]
    fn the_outer_timeout_cuts_an_inner_loop_that_has_time_left() {
        let mut c = Clock::new();
        let mut inner_end = None;
        let end = c.run_loop(100, 100, 20, |c, _| {
            // The inner loop alone would allow 1000 ticks.
            let e = c.run_loop(100, 100, 1000, |c, _| c.tick());
            inner_end = Some(e);
            Ok(())
        });
        // The inner loop sees a failure that is not its own; the outer one calls it a timeout.
        assert!(
            matches!(inner_end, Some(LoopEnd::Failed(21, _))),
            "{inner_end:?}"
        );
        assert_eq!(end, LoopEnd::TimedOut(1));
    }

    #[test]
    fn nested_loops_each_keep_their_own_iteration_counts() {
        let mut c = Clock::new();
        let mut inner_runs = Vec::new();
        let end = c.run_loop(3, 10, 1000, |c, _| {
            let target = c.done + 1;
            let mut taken = 0;
            let e = c.run_loop(target, 10, 1000, |c, _| {
                taken += 1;
                if taken == 2 {
                    c.done += 1;
                }
                c.tick()
            });
            inner_runs.push(e);
            // The outer condition counts completed inner runs.
            Ok(())
        });
        assert_eq!(end, LoopEnd::Held(3));
        assert_eq!(
            inner_runs,
            vec![LoopEnd::Held(2), LoopEnd::Held(2), LoopEnd::Held(2)]
        );
    }

    #[test]
    fn deadlines_track_the_soonest_limit_through_push_and_pop() {
        let mut d = Deadlines::new();
        assert_eq!(d.expired(u64::MAX - 1), None);
        d.push(50);
        d.push(30);
        d.push(80);
        assert_eq!(d.expired(29), None);
        assert_eq!(d.expired(30), Some(1));
        d.pop();
        d.pop();
        assert_eq!(d.expired(49), None);
        assert_eq!(d.expired(50), Some(0));
        d.pop();
        assert_eq!(d.soonest, u64::MAX);
    }
}
