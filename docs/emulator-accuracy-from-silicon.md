# Emulator accuracy gaps confirmed against silicon

Findings where a real console and PSoXide provably disagree. Each entry records
what was measured, on what, and how to reproduce it, so a fix can be verified
rather than argued about.

A gap only belongs here once it has been observed on hardware. Suspicions from
reading code belong in the relevant subsystem doc instead.

## Logical seeks after a data Pause (HWTEST 3.1)

Console recording E87, main payload 19F89E40. The initial 140 sectors
and the first sector after the jump are followed by 22 contiguous logical
seeks. The console delivered all 620 sectors without a route flag. Its
47 unrelated GPU rows completed all 1,128 repetitions. Exclude pair 6
of the separate gap sweep, whose actual delay was only 3 of 524 lines.

| First data after a contiguous seek, HBlanks | Console | Previous | Revised |
|---|---:|---:|---:|
| Median startup | 2275 | 577 | 2255 |
| Median absolute error | | 1698 | 51.5 |
| Mean absolute error | | 1417.8 | 603.6 |

These are calibration data from one console. Re-run the console image,
decode all stages and compare the first field of F0E through F3A at
stride two. Require all 29 route flags clear, including the seed.
All 95 pages decoded. The same 229 of 235 case statuses matched.

The active Pause starts a short window independent of the status bit.
GetStat, SetMode, SetLoc and another idle Pause preserve the window.
The next SeekL consumes it. The extra delay only applies at double data
speed, at the next unread sector, below LBA 16384, within eight sector
periods. The radius and time cutoffs are estimates. The console measured
first data, so the split between seek completion and ReadN is uncertain.
This models the median and misses early and late rotations. It leaves
ordinary ReadN, SeekP, audio and oracle fast reads alone. Save-state
format 19 includes the Pause timestamp. Memory cards are unchanged.

## Immediate 2x ReadN restarts on the inner disc (HWTEST 3.0)

Run 4F28, binary CRC 6B7FE189, is in
`docs/hardware-refs/px8-silicon-v3.0-house-4F28.txt`. For each of the
24 pairs add the Pause, actual gap and first-sector durations. Distances
are relative to the sector immediately following the old read. Both the
one-sector and twelve-sector sweeps completed with all flags clear.

| Relative sector | Software gap | Total HBlanks after one sector | After twelve |
|---|---|---|---|
| 0 | 32 | 1141 | 1138 |
| 0 | 105 | 3212 | 1144 |
| 0 | 262 | 2187 | 2178 |
| 0 | 524 | 2184 | 2178 |
| +1 | 0 | 1252 | 1254 |
| +163 | 0 | 1498 | 2538 |
| −163 | 0 | 1843 | 1839 |
| +317 | 0 | 1943 | 4025 |
| −317 | 0 | 2405 | 2419 |

The 50 contiguous House handoffs again had a median of 1144 HBlanks.
The old emulator gave 1154. Repeated measurements of the same seek
can differ by 1040 lines or twice that. Model the earliest observed
turn with an approximately ten-sector rotation. Delaying the command
by 262 or 524 lines reliably costs one turn. The exact threshold is
unresolved. At 105 lines the two trials differ by two turns.

For short implicit seeks, the signed distance shifts the angular slot.
Half the travel time estimated from the existing SeekL curve sets a lower
bound on the number of slots, an approximation to test with additional
distances. The command is still ReadN at double speed. This model is
limited to the first 1024 sectors and jumps of at most 320 sectors.
Explicit seeks, initial reads and stream cadence are unchanged. Check
further radii and repeat each delay before extending it.

### Checking 4F28 against the revised emulator

A cold replay of the v3.0 image (BIN SHA-256 prefix `4bbbbd91f9a57339`)
at `8d660a7d` produced main CRC `B892C3FC`. The previous build at
`393c3bf0` produced `2BB30403`. Both used the same 4F28 console sample
for comparison. This measures fit to the calibration run. Independent
console coverage is still needed.

| Measurement | Previous | Revised |
|---|---:|---:|
| Median absolute error, 24 restart pairs, HBlanks | 887.5 | 17.5 |
| Mean absolute error for the same pairs | 970.8 | 366.8 |
| Median absolute error, 50 contiguous House handoffs | 11 | 4 |
| Contiguous handoffs within 15 HBlanks | 38 | 47 |
| Exact case status and observed value, out of 235 | 162 | 182 |

The 12-sector lead followed by +317 still costs 4025 HBlanks on the
console and 1865 in the model. The 105-line gap after a one-sector lead
costs 3212 and 1145 respectively. These outliers explain why the mean
error remains large.

### Tracing disc and GPU handoffs

Set `PSOXIDE_TRACE_CD_START=1` before launching the emulator or gate.
The stderr events show SeekL/SeekP, ReadN/ReadS and Pause. Cycle stamps
are emulated cycles. The read delay is measured from acknowledgement
to the scheduled first data event. The previous LBA on a read may
already reflect an explicit seek. Inspect the preceding seek event for
the actual head displacement. The sector count on Pause tracks sectors
delivered by the drive. Ignore idle Pause events when counting transfers.

Set `PSOXIDE_TRACE_GPU_STOP=1` to report 32-bit DMA2 control writes that
clear START and change direction or sync mode while a list is active.
The unmodified v3.0 disc produced 119 such writes with the emulator
walker active, including 47 during the stress stage. The on-disc busy
counter is sampled only on timeout. A zero there says nothing about
successful attempts. The console stopped at set A row 10. The trace
identifies a risky sequence without assigning an unproven memory
corruption effect to the emulator. Leave both variables unset for
normal runs.

## Contiguous double-speed CD reads after Pause (2026-12-19)

SCPH-9002, HWTEST v2.28 House run B59F, binary CRC DD9DB672, five pages
in `docs/hardware-refs/px8-silicon-v2.28-house-B59F.txt`. Use the SDK's
`psoxide-hwtest house <file>` against the matched emulator capture F5D397FE.
Within each of the plain and copy trials pair the Pause of request i with
the first-sector time of i+1 when its LBA equals i's LBA plus received
count. This excludes the initial reads and the two backwards seeks.

Of 50 such pairs, 45 took 1134–1151 HBlanks, four 2174–2184 and one
3218. Median 1144.5 on the console, 1415 in the emulator. The separate
times vary widely. For example, in the plain trial 988 + 158 and
671 + 476 yield almost the same total. The time after first sector
through the last sector is already within ten HBlanks for all 54 reads.

Model the dominant phase as eleven double-speed sector periods from
Pause issue until DataReady. The guest also incurs a small unmeasured
gap between timers and polls for IRQs. Use only the observed command
sequence after a completed Pause with no intervening data, seek or mode
change. Allow up to one sector period for software to send SetLoc and
ReadN. This cutoff is provisional pending a controlled delay sweep.
The deterministic model does not add random late rotations. Exercise
the deadlines with `cargo test -p emulator-core --lib cdrom::`.

Still open: the first read after boot (11042 vs 528 HBlanks), the
second trial's initial read (826 vs 2914), and both returns from LBA
981 to 664 (1535 and 1531 vs 4084). Measure controlled head positions
and idle durations before changing seek or spin-up costs. Neither
House trial reproduced a console hang.

## The first complete capture (2026-07-26)

`docs/hardware-refs/px7-silicon-2026-07-26.txt`, HWTEST v1.4, recovered from a
console recording via `tools/hwtest-video-qr.py` and CRC-valid. 158 values differ
from PSoXide. Compare with `make hwtest-silicon SILICON=<that file>`.

The harness validates itself on this capture: console single-speed reads measure
13.20 ms/sector against a 13.33 ms spec, and double-speed 6.49 against 6.67. The
CD numbers below are therefore trustworthy in absolute terms, not just relative.

### GPU rasterisation is pixel-exact

All 22 bit-exact raster hashes match silicon, every primitive family and edge
case. Whatever else differs, the rasterizer draws the right pixels.

### CD-ROM seek: far too fast, and distance-independent

| Seek | Console | PSoXide |
|---|---|---|
| +1 sector | 181 hblanks (12 ms) | 12 |
| +16 | 1239 (79 ms) | 13 |
| +128 | 5679 (361 ms) | 761 |
| +512 | 3022 (192 ms) | 763 |

The console cost tracks head travel; PSoXide returns essentially two values
regardless of distance. Any game whose streaming budget depends on seek cost is
being modelled optimistically by one to two orders of magnitude.

#### The seek data does not support a model yet

Attempted 2026-07-26, not implemented. Four distances is too few, and they are
non-monotonic: +128 sectors measures 361 ms while +512 measures 192 ms. Neither
a linear nor a square-root fit through the endpoints gets within 2x of the
middle points (both land ~0.2-0.5x at d=16 and d=128). No monotonic physical
model reproduces this, and baking a non-monotonic table into the emulator would
encode one disc's anomaly as hardware behaviour.

What it needs: more seek distances, several repeats each, ideally on more than
one disc, so an outlier is visible as an outlier. That is a guest-side change to
records `0x90`-`0x93`, so it wants doing before the next burn rather than after.

### CD-ROM read: four times too SLOW

Console 13.20 ms/sector single speed, 6.49 double, both within 1% of spec.
PSoXide takes 53.5 ms/sector, so a data read costs 4x what it should. This is the
opposite direction to the seek error, so the two do not cancel.

The constants are NOT the problem: `CD_READ_TIME` is 451,584 cycles, exactly
13.33 ms, and `sector_read_cycles()` halves it for double speed. Both are right.
The 4x is somewhere in the DataReady scheduling. `cdrom.rs` pushes a due
DataReady event out by `CD_READ_TIME / 2` whenever a CD IRQ is still pending
unacknowledged, which is a plausible contributor but accounts for 1.5x at most on
its own.

Confounder to rule out first: the probe acknowledges INT1 without ever reading
the sector data. Real software drains the sector; if the emulator's pacing
depends on that, the 4x is partly the probe's own doing and the fix belongs in
the guest. Settle this with emulator-side instrumentation of actual INT1
deltas before changing any scheduling.

### CD-DA contention: no measurable effect, on either

`0x9B` (read with audio playing) against `0x9C` (audio stopped) measures 1647
against 1657 hblanks on console: no contention at this granularity. A negative
result, and worth recording as such, since the premise of the probe was that
hardware would show a penalty here.

### GPU fill: the emulator rasterises on the CPU's timeline

Console fills are 3x to 80x faster than PSoXide for small primitives, and
SLOWER for large ones (`gpu_fill_rect_mono_16x32`: console 24021, PSoXide
13804). The two are not measuring the same thing. Hardware absorbs packets into
the FIFO and draws in the background, so the CPU-side interval reflects
submission until the FIFO backs up; PSoXide appears to rasterise during the GP0
write, putting draw cost on the CPU's clock.

`gpu_fill_quad_flat_4x64` matches almost exactly (9987 against 10114) because at
that size the console genuinely blocks, which is consistent with this reading.

This is the data that was missing to model GPU timing at all, and it says the
current model overstates CPU cost for small draws and understates it for large.

### SIO: one pad pacing does not work on hardware at all

| Variant | Console | PSoXide |
|---|---|---|
| 0 | 7516 | 375 |
| 1 | **no response** | 1391 |
| 2 | 9587 | 3439 |
| 3 | 12304 | 6521 |

Console polls take 2x to 20x longer, and variant 1 gets no valid reply at all
while PSoXide answers happily. That is the SCPH-1200 setup-delay family of
problem, now a standing measurement rather than a session of guesswork.

### MDEC

Table uploads cost the console about 1.6x what PSoXide charges (99 against 66
cycles for a 16-word luma table). Decode is roughly linear on console (4205 for
one macroblock, 7463 for two) and wildly non-linear in PSoXide (3119, then
39374), which points at the emulator's lazy decode-on-read rather than at
hardware.

#### Reset latency and the lost enable (hardware tests v1.26, modelled)

SCPH-9002, 2026-09-26, `mdec_diag` / `mdec_reset_trace` / `mdec_frame_control`
records. Timer 2 clocks from just before the reset write:

| Trace | Console | PSoXide now |
|---|---|---|
| reset from idle | 13: 0x80040000, no change | 8: 0x80040000 |
| reset from busy | 13: 0xA0040000, 39: 0x80040000 | 9: 0xA0040000, 44: 0x80040000 |
| from busy, enable straight after | 15: 0x60000000, 41: 0x80040000 | 13: 0x60000000, 48: 0x80040000 |

The differences are the trace loop's read spacing, not the model: PSoXide's
loop samples 18-25 cycles apart, so 44 and 48 are the first samples after the
modelled 39-cycle window.

A control write that lands a few cycles behind the reset is swallowed: the port
reads the written word back until the reset completes, and the DMA enables it
carried are gone. An open-source library's order (reset and enable back to back, 2 cycles
apart in PSoXide's write timing) failed 8 of 8 runs from idle and from busy,
stuck at its first table upload with status 0xA004001F and DMA0 idle (CHCR
0x01000201, 0 words moved). The v1.25 driver, whose build left the enable 2
cycles behind the reset too, failed the same way on the v1.25 disc; the same
source rebuilt for v1.26 put it 7 cycles behind and worked 8 of 8, including
the four runs that reset a busy MDEC. So the loss is bounded by the write
spacing, not by the whole busy window. `RESET_CAPTURE_CYCLES` (5) sits between
the two; silicon does not pin it closer.

#### Decode throughput (v1.26 FMV profile)

The console's FMV cuts spent, per frame, 1077k cycles on the bitstream, 952k
on MDEC decode plus column upload and 265k waiting, and showed 127 of 224
frames. With DMA1 at 8 cycles per word the same player profiled at
1318k / 679k / 323k and showed 156. With DMA1 at 24 cycles per word the whole
75 s movie profiles at 1016k / 960k / 291k with 43% of frames late, the
console's 43%. 24 is now the default (`MDEC_OUT_CYCLES_PER_WORD` in `bus.rs`).
It is a throughput fit to this one workload, not a measured per-word latency.

Also modelled from the same capture: DMA0 moves nothing until the MDEC raises
its data-in request (enable set and parameter words outstanding), the status
parameter field reads 0 after a reset and remaining-1 (FFFFh when none)
afterwards, and a frame fed and drained by the CPU comes out whole (38400 of
38400 words, sum equal to the DMA path).

## SIO: the pad's setup delay is not modelled at all

**Status:** open, fully characterised. **Found:** 2026-07-26, HWTEST v1.5 capture
(`docs/hardware-refs/px7-silicon-v1.5-2026-07-26.txt`).

A twelve-point sweep of the setup delay between selecting the controller and
clocking the first byte. The console has a hard threshold; PSoXide has none.

| Setup spins | Console | PSoXide |
|---:|---|---|
| 0 | **no reply** | 378 |
| 64 | **no reply** | 891 |
| 128 | **no reply** | 1403 |
| 192 | 8587 | 1915 |
| 256 | 8771 | 2432 |
| 512 | 10541 | 4475 |
| 1024 | 14077 | 8571 |
| 1536 | 17615 | 12667 |

Two separate defects. PSoXide **answers a poll that real hardware ignores** at
every delay below 192 spins, so guest code with too short a setup delay works in
the emulator and fails silently on a console. And once the pad does reply, the
console takes 2-5x longer per poll than PSoXide charges.

This is the SCPH-1200 controller problem, previously a remembered anecdote that
cost a debugging session, now bracketed to between 128 and 192 spins. The SDK's
`DEFAULT_SETUP_SPINS = 1024` is safely above it, and now demonstrably so rather
than by luck.

One caveat: an earlier capture saw setup 0 reply once. The boundary is not
perfectly repeatable, which is expected of a physical handshake, but everything
below 192 failed in the sweep run.

## CD seek is variance-dominated, not distance-dominated

**Status:** closed as "do not model as f(distance)". **Found:** 2026-07-26.

Ten distances, five repeats each, min/median/max retained:

| Distance | min | median | max |
|---:|---:|---:|---:|
| 1 | 11.3 ms | 11.5 | 12.6 |
| 4 | 51.2 | 51.4 | 51.6 |
| 8 | 104.9 | 105.1 | 117.9 |
| 16 | 104.5 | 104.7 | 105.3 |
| 32 | 289.3 | 289.4 | **552.8** |
| 64 | 159.7 | 173.6 | 318.1 |
| 128 | 137.3 | 137.6 | 137.7 |
| 256 | 90.7 | 91.1 | 91.6 |
| 512 | 151.8 | **310.2** | 310.5 |

Still non-monotonic with ten points, and now the reason is visible: the spread
within one distance (32 sectors ranges 289 to 553 ms) is larger than the spread
between distances. Seek cost here is dominated by rotational position and head
settling, not by how far the head travels. Backward seeks confirm it, differing
from forward in opposite directions at 64 and 256 sectors.

**Consequence:** the earlier plan to replace `SEEK_SECOND_RESPONSE_CYCLES` with a
distance model was wrong, and would have encoded noise. The defensible change is
to keep a constant and raise it: PSoXide's 53 ms sits below almost every console
sample, whose typical cost is 100-300 ms. That is a one-line change with a
measured target, and it wants checking against game boot paths since seeks
getting several times slower can expose timeouts.

## SPU: an all-zero ADSR does not decay

**Status:** open. **Found:** 2026-07-26, console recording, HWTEST v1.2 disc.

Writing `ADSR = 0` (both halves) sets sustain level 0. On real hardware the
envelope therefore runs attack, then decays to silence shortly after key-on. In
PSoXide the voice holds its key-on level indefinitely.

Measured on the same guest binary, RMS per second of the hardware-test audio
readout, which keys one voice on and lets it run:

| | Envelope |
|---|---|
| Console | 863, 452, then silence. Gone in ~3 s |
| PSoXide | ~897 flat, unchanged after 44 s |

The console recording is `2026-07-26 12-29-39.mov`; the emulator side
reproduces with any build of the disc predating v1.3, since v1.3 stops using
that ADSR:

```sh
make hwtest-audio     # writes build/hwtest-audio.wav
```

then take RMS per second of the result.

**Why it went unnoticed:** the emulator's SPU parses ADSR into phases and
carries a `sustain_level` field, so the configuration is decoded; what does not
happen is the decay running down to a sustain target of zero. Anything relying
on a held voice therefore behaves in the emulator and fades on hardware.

**Blast radius:** any guest that keys a voice on with a zero ADSR expecting it
to hold. The SDK's `Adsr::passthrough()` documented itself as exactly that
("voice stays at key-on volume until key-off"), which is how the hardware-test
disc came to use it and lose 80% of its payload on the first console capture.
That doc comment is corrected as of the same change.

## Conformance: 13 observations diverge

**Status:** open. **Found:** 2026-07-26, partial console capture, HWTEST v1.3.

Only page 1 of 5 was recovered, which carries the header and the first 138 of
173 conformance observations. Thirteen of those 138 differ from PSoXide. The
timing records and precision values live on the unrecovered pages and remain
unknown.

| Case | Group | Test | PSoXide | Console |
|---:|---|---|---|---|
| 10 | IRQ | GPU IRQ visible through I_STAT | `0x0000000C` | `0x0000000A` |
| 17 | GPU | GP0 IRQ set + GP1 ack | `0x00000001` | `0x00000000` |
| 23 | SPU | SPUSTAT readable | `0x00000800` | `0x00000000` |
| 32 | TMR | mode read clears sticky flags | `0x00000003` | `0x00000001` |
| 44 | SIO | direct port 1 pad poll stability | `0x00737373` | `0x00414141` |
| 46 | GPU | DMA direction mode latch | `0x00000004` | `0x0000000B` |
| 49 | GPU | GPU IRQ1 flag settle latency | `0x00010001` | `0x00010000` |
| 52 | GPU | DMA-direction readback values | `0x000000A0` | `0x000000D6` |
| 121 | GTE | LZCR settle +1 | `0x0000001F` | `0x00000008` |

Cases 14, 15, 38 and 51 also differ but are raw timer counts, where a small
difference is expected rather than a defect; they are listed here only so a
later capture is not mistaken for a new finding:

| Case | Test | PSoXide | Console |
|---:|---|---|---|
| 14 | timer2 free-run increments | `0x00009251` | `0x00009253` |
| 15 | timer1 scanline range | `0x00000070` | `0x00000049` |
| 38 | timer1 HBlank clock advances | `0x00000228` | `0x00000227` |
| 51 | timer0 dot/system tick counts | `0x92A71CB6` | `0x925D1CC4` |

The three startup scan digests (CPU, GTE, SPU register-behaviour fingerprints)
match exactly, so those subsystems agree at the level those scans probe.

Case 15 is worth singling out: `0x70` against `0x49` is a 27-line difference in
the scanline range, far larger than counter jitter, and case 23's `0x800`
against `0x000` is an entire SPUSTAT bit that PSoXide reports and the console
does not.

## Triage of the 13 conformance divergences

Investigated 2026-07-26. Most are NOT quick wins, and it is worth being precise
about why rather than filing thirteen tickets.

**Already known, blocked on FIFO/latency modelling (cases 10, 17, 46, 49, 52).**
The suite itself marks these `info` and says so in the source: *"Racy on
silicon: both the GPUSTAT.24 and the I_STAT observations race the GPU command
FIFO and flip run-to-run"* and *"the GPUSTAT bits 29-30 readback lags the GP1(04)
write through the FIFO"*. They flip between runs on hardware, so the console
values recorded above are one sample of a race, not a target to match. Closing
them means modelling GPU FIFO latency, which is gated on CPU cycle accuracy.

**Instantaneous snapshots of toggling state (case 23).** `SPUSTAT readable`
reads the register once. The difference is bit 11, "writing to first/second half
of capture buffers", which toggles continuously as the SPU runs. A single read
landing on a different phase is not a defect.

**Environmental (case 44).** `direct port 1 pad poll stability` depends on the
physical controller and what it reports; an emulated pad answering differently
from an SCPH-1200 is expected.

**Raw timer counts (cases 14, 15, 38, 51).** Small differences are jitter. Case
15's 27-line gap in the scanline range is larger than that and may be real, but
it needs a second capture to separate from a one-off.

**Genuinely actionable: case 32, `mode read clears sticky flags`.** See below.

## Timers: registers are read without catching up first

**Status:** open, root-caused, not yet fixed. **Found:** 2026-07-26.

The test sets Timer 2 to target 24 with reset-at-target, lets it free-run, then
reads the mode register twice. Reading mode clears the sticky reached-target
flag, so the expected result is "set on the first read, clear on the second".
PSoXide gives exactly that (`0x3`). The console gives `0x1`: set on the first
read, and *still set* on the second.

The console is right, and for a mechanical reason. The timer is free-running at
the system clock with a target of 24, so it reaches target every 24 ticks, which
is fewer cycles than two consecutive MMIO reads take. The flag is genuinely
re-latched between the two reads. It cannot be otherwise on hardware.

PSoXide never sees this because `Timers::read32` returns the register value
without advancing the timer to the current cycle first, and the bus timer-read
paths (`bus.rs`, the 8/16/32-bit branches) call it directly. Between two
adjacent reads the emulated counter does not move at all.

The code already anticipates the behaviour it does not implement:

> Reading mode acknowledges both sticky reached flags. If the counter is still
> at its terminal condition, hardware may latch the target flag again on a later
> timer clock.

**Fix shape:** advance the timers to the current cycle before servicing a timer
register read, the usual catch-up-on-access pattern. `Timers::advance_to` already
exists and `bus.rs` already calls `advance_to_video` elsewhere, so the pieces are
there; the read paths need the current cycle and video parameters threaded in.

**Expect fallout.** Making timers advance on access will move timing-derived
numbers across the suite, so the emulator baseline will need re-pinning and the
change wants checking against the timing records rather than landing blind.

## The first FULL characterisation capture (2026-08-07)

HWTEST v1.17, all five PX8 pages plus SB4 recovered from one console
recording. This is the capture the note at the bottom of this file was
waiting for, and most of what it found has already been fixed in v1.18.
What it leaves open:

### SPU RAM uploads do not land on silicon (the WRITE, not the read)

The v1.18 capture settles which half is broken, and it is the write.

Precision 002-017 are the raw words of a 64-byte DMA upload read straight
back. Undoing the documented unstable-read shape (one `0xFFFF` inserted
per DMA block, everything after it shifted by a halfword) reconstructs
SPU RAM as `0000 C0DE 0111 9C00 DD65 ...` against an uploaded `0000 C0DE
0111 C0DE 0222 ...`. **Only the first 6 bytes of 64 arrived.** Precision
039-042 read back a region written through the manual FIFO and match it
in **zero of 8 halfwords**.

Both readings are trustworthy: precision 037/038 hash the same region
through two different block shapes with the override armed and agree
exactly (`0x083B6E3D`), so the read path is self-consistent. A read that
were itself corrupting would not reproduce the same content twice at two
shapes.

This is the same fault as the demo disc's NitroXide tone. psx-sfx writes
a 16-byte parking block after every sample; a voice that finishes parks
on it and loops it forever. Emulator-side tests
(`a_correct_parking_block_is_silent_however_long_it_loops` and its
corrupted counterpart) show a correct block renders an exact 0 while one
whose header was replaced by `0xFFFF` self-loops audibly at 44100/28 Hz
= 1575 Hz -- the tone the console recording carries.

What is still open is WHY the write stops. `upload_adpcm` picks the
largest DMA block size dividing the payload, so 64 bytes go as a single
16-word block, which is the SPU's entire 32-halfword transfer FIFO with
no DRQ pause inside it. Conformance `0xBC`-`0xBF` ask the four questions
that separate the candidates: is the read stable, do the DMA and FIFO
writes agree with each other, does writing the transfer address after
arming the mode fix it, and does pacing the same payload as four
4-word blocks fix it.

### SPU RAM readback is lossy on silicon even with the DMA override armed

Conformance `0xA6` (DMA round trip) and `0xA7` (manual-FIFO round trip)
upload a known block to SPU RAM and read it back. Both still FAIL on
console (`B00FF59A` / `736B7C0F` against the analytic `D24F8305` /
`574B8A35`) after the v1.17 fix that arms the memory controller's SPU DMA
timing override (`1F801014h` bits 24-27) around the readback. The
emulator now PASSES both, so it is the permissive one.

The override was the right fix for the emulator, and PX7 precision values
036-038 show stable-mode reads being faithful on silicon, so the residual
corruption is NOT the unstable-read shape this suite already models. The
write side is the remaining suspect. The observed hashes move between
builds while staying stable within one, which points at content rather
than timing.

### NCLIP and projection history (case 139)

[HWTEST v3.0 run 4F28](hardware-refs/px8-silicon-v3.0-house-4F28.txt)
(binary CRC 6B7FE189) and both v2.18 console runs agree across these
controlled vertex swaps. Numbers below are hexadecimal MAC0 readings.

| Capture | 116–120 | 126–134 | 138 | 139 |
|---|---|---|---|---|
| v1.24 console | PASS 64 | 874 | AFE | PASS F3A |
| v2.18 and v3.0 consoles | FAIL 0 | AC4 | 1026 | PASS 165A |
| v3.0 emulator before change | PASS 64 | 874 | AFE | FAIL F3A |

Case 139 checks that two readings agree. The full determinant is 0x3E7E.
Both observed PASS values differ from that, so a pass alone cannot
establish correct timing. The newer recordings are also why reproducing
the zero in 116–120 matters even when the guest labels it FAIL.

Only RTPT now establishes projection history. NCLIP retains live history
but cannot start it. In a CPU-only run, the two early positive products
can then see both old coordinates throughout the sequence. The CPU
regression test `nclip_cpu_only_poison_sequence_matches_v3_and_v218`
checks the swaps, both reads for 139 and the small triangle. The cause
of the historical split remains unproven.

The separate 4F28 AVSZ3 probes returned 15998, 3898, 15998, 3898 at
both zero and one NOP. The v2.28 probes below use the same aligned
instruction bursts and give different answers. The emulator retains
the v2.28 model here (28/36 reads match 4F28). Repeat both sequences
in the same boot with controlled preceding state before changing this
window. The SXYP path in case 173 also remains open.

### Direct SXY2 writes before NCLIP (2026-12-19)

[Run 74D0](hardware-refs/px8-silicon-2026-12-19-v2.28-overlap.txt)
on an SCPH-9002 returned all four pages, binary CRC 75316B84. The
v2.28 GTE overlap session used AVSZ3 to clear projection history, then
issued consecutive MTC2 writes to SXY1 and SXY2. It varied the previous
SXY2 coordinates and the number of NOPs before NCLIP. Both MAC0 reads
agreed in every trial.

| NOPs | Hardware MAC0 in prior-coordinate order | Emulator before fix |
|---|---|---|
| 0 | 15998, 3898, 17822, 5722 | same |
| 1 | 15998 in all four trials | 15998, 3898, 17822, 5722 |
| 2 or 4 | 15998 in all four trials | same |

The CPU now limits stale input products to the adjacent instruction
when a CPU write replaces CPU-written SXY2 without active projection
history. The two FIFO controls also gave 15998. The experiment leaves
timing after RTPT open.

Replay all 18 probes with
`cargo test -p emulator-core --lib nclip_input_phase_matches_scph_9002`.

### The CPU does not stall on COP2 reads

`0xB0` brackets `nclip` plus an immediate `mfc2` against a two-nop
baseline on Timer 2 and reads `lo=8, hi=9`: reading MAC0 the instruction
after issuing NCLIP costs no more than two NOPs. psx-spx and DuckStation
both describe a read interlock that stalls until the command completes;
this console has none, which is precisely why partial MAC0 values are
observable at all. Any future GTE latency work has to start here.

### The demo-disc glyph corruption is in the glyph rect path

`0xB3`-`0xB5` all fail on console. `0xB4` (blit of the render-to-VRAM
text cache) and `0xB5` (the same text drawn directly) return the SAME
hash on silicon, exactly as they do in the emulator, so the cache round
trip is faithful and the corruption happens when the 4bpp glyph
rectangles are rasterised. Per-glyph probes `0xB6`-`0xBA` landed in v1.18
to name the guilty glyph; alignment alone does not explain it, since 'r'
shares 'f''s atlas row and its `u&3==3` start and renders correctly on
screen.

## How these get found

The hardware-test disc is the instrument: `make hwtest-silicon SILICON=<pages>`
diffs a console capture against the emulator record by record. A gap that shows
up as a moved number there is far cheaper to act on than one inferred from a
game misbehaving.

A full characterisation capture was finally recovered on 2026-08-07 (all five
PX8 pages plus SB4, from one recording, decoded by `hwtest-video-qr.py` in a
single pass). The older findings above predate it and came from a single
recovered QR page; the SPU ADSR gap came from the *shape* of a failed capture
rather than its contents.
