# Testing: the fleet gate

Every game in the library is tested by playing it. `psoxide-gate` drives the
game headlessly through the route a player takes (boot, splash, menus, new
game, each major feature), captures frames along the way, and judges them on
the CPU renderer and on the hardware renderer the app uses. It lives in
`tools/psoxide-gate`.

It exists because narrower gates let real bugs through. A New Game freeze after
the first cutscene passed every check that jumped straight to gameplay. A
garbled splash text passed every check that compared CPU frames, because the
fault was in the hardware renderer's upscale. Ships that bounced after a jump
passed a parity check that only measured ship 0. No kickoff countdown shipped
because nothing asserted anything after a goal. A person had to find each one.
The rules below close those holes.

## The rules

1. **A journey is required before a library swap or a main landing.** A game's
   `tests/journey.toml` must be green on the disc being shipped, and the contact
   sheet must have been looked at (frames, not just the exit code).
2. **New features ship with journey steps or asserts.** A change that adds a
   screen, a mechanic or a mode adds the steps that reach it and the checks that
   prove it works. A bug fix adds the check that would have caught it.
3. **Parity and remake work measures every entity.** A comparison against a
   reference covers each car, ship, enemy and actor, never only the first one.
   Use `ram` asserts with `each` for arrays.
4. **Goldens change deliberately.** A frame changes only through
   `psoxide-gate bless`, after reading the diff report.
5. **Known failures are marked, not hidden.** `expect_fail = true` reports XFAIL
   and passes for an evaluated assertion. XPASS fails until its marker is removed.
   A broken symbol or unreadable RAM fails even with the marker.

## Running it

Every run checks GPU list nodes against the 16-word FIFO (`PSOXIDE_CHECK_GPU_LL_FIFO=1`, set by the gate unless you set the variable; `=0` turns it off), because silicon freezes on a longer node and the emulator does not. It also fails a run that changes `cache_control` bus bits 13..16, 7 or 3, or sets `SR.IsC` (the BIOS `FlushCache`), while any DMA channel is busy (`PSOXIDE_CHECK_CC_DMA=1`, same default and `=0` switch; `warn` prints and counts instead of failing; see `docs/cache-control-dma-tripwire.md`).

```sh
cargo build --release -p psoxide-gate        # or: make gate
psoxide-gate list                            # each game, journey and whether it exists
psoxide-gate run nitroxide                   # one game, library disc
psoxide-gate run tests/journey.toml --disc dist/game.cue   # a journey file, a specific disc
psoxide-gate run all --jobs 2 --strict       # release gate (at most 2 emulator runs at once)
psoxide-gate bless oot                       # rewrite goldens, with a review report
```

Exit code 0 means every selected journey passed. 1 means a check failed or a
journey aborted. 2 means bad usage or an unreadable file. `--strict` is the
release gate: it requires a journey, checkpoints and CPU1, HW1 and HW3 at every
checkpoint. A missing named journey always fails. `make gate` uses `--strict`.
`make gate-pgo` runs the same gate from the profile-guided build (`target/pgo/release/psoxide-gate`, built by `make build-pgo` from `pgo/psoxide.profdata.gz`): identical results and frames, about 10 to 18% less CPU time per journey. Use it for long runs; a plain build stays the reference.

`--no-hw` and reduced `--scales` are diagnostic options and cannot pass the
release gate. The report goes to `gate-report/index.html` (or `--out`).

Which disc runs: a fleet name or `all` boots the library disc, the one a player
launches. A journey path boots the journey's own `disc` list, the game's normal
build output. `--library` and `--build` force either, `--disc` names one. The
`--repo name=/path` flag points a game at a different checkout (for example a
worktree) while its fleet entry stays the same.
An explicit `--library` or `--build` fails if that disc is absent; it never
substitutes the other one.

The fleet manifest is `tools/psoxide-gate/fleet.toml`: library entry, repo, and
journey path per first-party game. A game without a journey shows as MISSING.
Third-party titles are covered by the emulator's `validate` manifests instead.

## Entry states

The gate boots on the retail-modelled HLE state, so a program that depends on state a BIOS leaves (vector words, DMA priorities, SPU volumes, CD mode, zeroed RAM) cannot fail it. `--entry-state openbios` and `--entry-state hostile[:SEED]` (or `PSOXIDE_ENTRY_STATE`) boot the same journeys on another documented state; see `docs/entry-states.md`. A golden mismatch under one is a finding about the program, not a regression, and `bless` refuses to run with one set. Every PSoXide program must work on every Sony BIOS and on OpenBIOS, so a release candidate runs its journey under `hostile` for several seeds.

## The report

`index.html` is a contact sheet. Each checkpoint writes a labeled matrix PNG:
CPU1 (reference), HW1 and HW3 across the first row at their native image sizes.
The second row shows HW1 versus CPU1 at 3x presentation size, then the surviving
HW3 differences. Both paths first map each RGB channel to its high five bits,
then use the same 5-to-8 bit expansion. This is deterministic normalization,
not channel tolerance. Cells print raw, normalized exact and surviving counts.
Magenta marks surviving differences over a dimmed normalized reference. Embedded labels identify mode,
scale, checkpoint, recorded frame identity and tick. Where the capture schema
has no video-frame counter, the label explicitly says `frame unrecorded`;
the emulation tick is a separate clock and is never substituted for a frame.

Raw captures and historical golden images are retained separately as data.
Nearest-neighbour CPU1 enlargement is comparison-reference data, not a render
mode. The only release render modes are CPU1, HW1 and HW3.

Every HW3 capture has paired reference/HW3 crops at 1:1 source-pixel size:
full-frame text/HUD coverage, declared strict regions, and every 64x64 tile
containing any surviving difference, including partial edge tiles. There is no
ranking, crop limit or omitted differing region. `<checkpoint>.crop-coverage.tsv`
records each rectangle and projected surviving count; non-overlapping tile
counts must sum to all surviving hardware pixels, with `omitted=0`. A native
3D error projects to its complete 3x3 hardware box for the display and crop audit.
`<checkpoint>.exact-diffs.tsv` separates raw counts, normalized exact counts,
2D hardware-pixel survivors and 3D native-pixel survivors. Raw captures and
raw zero-threshold diff PNGs remain separate data. Each game's sheet ends with
its established differences and unresolved buckets, or `clean`; incomplete
hardware captures cannot be clean. Never sum hardware and native pixel counts.

## The render matrix

Every checkpoint with `no_matrix` unset captures CPU1, HW1 and HW3 from the
same emulated state (`render.scales` changes the hardware list in diagnostic
runs). The CPU rasterizer runs at native resolution. The hardware renderers
run alongside it throughout the journey, fed each tick's GP0 log as in the
window, so the persistent target holds what a player would see.

- **CPU vs golden.** Exact by default. This catches any change to what the
  game draws.
- **2D content.** Text, HUD, sprites and axis-aligned textured quads compare
  exactly after normalization, at HW3 against nearest-neighbour CPU1: all nine
  hardware pixels of a native pixel equal the CPU pixel. No
  radius, channel or fraction allowance can hide shifted/missing glyphs.
  Declare native bounds with `strict = [{ x, y, w, h }]` or
  `comparison.two_d`. Conservative bounds include transparent holes and
  override polygon classes; they never hide underlying text/HUD errors.
  The renderer keeps the colour of an axis-aligned textured quad constant over
  each native pixel (a sheen over text steps per pixel), so such a region is
  exact at 3x even with Gouraud colours. A strict region must hold only 2D
  content: 3D surfaces (a held item, scenery) shade and rasterize at finer
  than native pixels at 3x by design and do not belong in one.
- **HW1 content.** Normalized channels compare exactly, including polygon edges.
  The hardware renderer reproduces the console's 5-bit colour arithmetic where
  it is visible: the four semi-transparency modes blend on 5-bit codes (the
  source is cut to its code and scaled so the fixed-function blender lands on
  the CPU's result for every pair of codes), and lines follow the console's
  own pixel walk, so HW1 equals CPU1 and any difference is a renderer fault.
- **3D content.** Only explicit final visible polygon runs qualify at HW3. Box-average
  canonical normalized 8-bit hardware channels, round once to an 8-bit channel,
  and compare to native CPU1. Never requantize the average to 5-bit codes.
  Interiors remain exact. A polygon's declared
  `edge_channel` (at most 24 display levels) applies only within half a native
  pixel of its finite actual boundary, and only on its final visible pixels.
  Hidden edges and overlapping final ownership are invalid. Axis-aligned
  textured quad opcodes are always 2D even if supplied as polygon metadata.
  Metadata vertices use a simple convex perimeter. Convert GP0 quad packet
  order (a triangle strip) to perimeter indices 0,1,3,2; malformed/bowtie
  metadata is rejected. Unsupported geometry stays unresolved and exact.
- **Unclassified content.** Everything not declared above. At HW1 every pixel
  compares exactly. At HW3 the **centre** hardware pixel of each 3x3 block
  compares exactly with the CPU pixel, and the other eight are not compared.
  This is not a tolerance. The CPU rasterizer samples a polygon, its colour
  and texture planes at the corner of each native pixel; the hardware renderer
  shifts polygons by half a native pixel at 3x and evaluates the same planes at the
  centre of each block, so the centre sample is the CPU's own sample
  point: same coverage, same texel, same colour, same blend arithmetic. Any
  difference there is a hardware renderer fault, at every scale. The other
  eight sub-pixels are what the upscale adds (finer edges, texel boundaries
  and gradients inside the pixel); a 1x frame holds no value to compare them
  with, and requiring them to equal the CPU pixel could never pass a textured
  or shaded surface. (Until 2026-10-23 they were compared exactly, which made
  every 3D HW3 comparison fail. Bleed or shift of 2D content is still caught,
  by the 2D rule.) The count of uncompared sub-pixels is printed with every
  such result. Survivors are reported as unresolved; never declare them 3D
  errors just because they differ. Final contribution data for a 3D class
  must come from observable primitive/state evidence or an explicit reviewed
  region declaration; historical triangle unions and image gradients are
  insufficient. Invalid geometry, ownership, bounds or provenance fail closed.

The renderer test `scaled_gouraud_slivers_keep_their_vertex_colours` checks
the extra colour samples that a CPU1 comparison cannot validate. It derives
the expected colour from the original triangle at each covered sample at
2x, 3x and 4x, including clipped rows and neutral-texture modulation.
Run it with `cargo test -p psx-gpu-render scaled_gouraud_slivers` on a host
with a graphics adapter. The separate CPU parity test covers 3x centres.

`comparison.polygons` records the observed GP0 `opcode`, perimeter-ordered
native `vertices`, non-overlapping final `visible` pixel runs, `evidence` and
`edge_channel`. Capture manifests bind this declaration to full raw-image,
source-report and BIN hashes. A 3D mask must exclude occluded contributions;
mixed transparency remains exact unless its visible classes are established.

Frames the hardware renderer defers to the CPU (24bpp, screen offset, 480i
field rendering) are reported SKIP with the reason in diagnostic runs. A
required renderer SKIP fails the release gate.

`tolerance` and `mask` continue to apply to CPU golden/assert comparisons.
Hardware comparisons do not ignore masked pixels. The old `hw1`, `hwn` and
`render.strict` channel tolerances are gone (the gate stopped reading them when
comparison became exact) and a journey that still names them is rejected as an
unknown key. Hardware tolerance exists only at explicit visible polygon edges. A capture refresh reports new presentation analysis,
preserves prior acceptance receipts, and is not a fresh installed-disc run.

## Journey files

`tests/journey.toml` in the game repo, beside `tests/golden/<name>/*.png`.
TOML, unknown keys are errors. Top level:

| key | meaning |
|---|---|
| `name`, `title` | id for the golden folder and report; display name |
| `disc` | disc images relative to the repo root, first that exists |
| `symbols` | ELF, lld link map or `address name` list, repo-relative, all loaded |
| `addr` | table of fixed addresses by name |
| `pad`, `pad2` | `analog` (default), `digital`, `dualshock`; port 2 defaults to `none` |
| `memcard` | `fresh` (default) or `none` |
| `max_ticks` | hard stop |
| `[render]` | `scales` default |

Time is in route ticks, the headless frontend's clock: one vblank period of
emulated cycles, about 60 a second. `launch --press` and the editor's tape use
the same tick, so a route found with one reproduces in the other.

Steps are tables, run in order:

- **Input.** `press = ["cross"]` (cross circle square triangle start select up
  down left right l1 r1 l2 r2 l3 r3), `lstick = [x, y]`, `rstick = [x, y]`
  (0..255, 128 centred, y 0 up), `hold` ticks (default 4, one pad poll), `wait`
  ticks of rest afterwards, `repeat` to do hold + wait several times.
- **Port.** `port = 2` sends the step's input to pad 2 (the journey needs
  `pad2`). `[step.other]` holds a second pad's `press` / `lstick` / `rstick` on
  the other port during the same hold, for two-player play. Every step says
  which port it uses; the default is 1.
- **Plain wait.** `wait = 300`.
- **Conditional wait.** `wait_until = { kind = "...", ... }` with `timeout`
  ticks (default 3600). A timeout aborts the journey and reports the frozen
  frame. Allowed kinds: `ram`, `expr`, `pixels`, `flat`, `not_flat`,
  `dark`, `not_dark`. Prefer these to long fixed waits: they keep a journey aligned
  when a build loads faster or slower, and a freeze becomes a precise failure.
- **Conditional input hold.** `lstick = [128, 0]` with
  `hold_until = { kind = "ram", sym = "PLAYER_POS", offset = 8, signed = true, op = "le", value = 690 }`
  and a required positive `timeout` keeps the ordinary pad input down until
  the condition succeeds or the tick bound expires. The pad is released on
  success, timeout and guest error; `wait` can add rest after release. RAM and
  pixel conditions use the same fields as assertions. `expr` conditions work too. `hold`, `repeat`,
  `wait_until`, tapes and card actions cannot share this step.
- **Poll-synchronous steps.** `sync = "poll"` on an input, `wait`, `wait_until` or tape step
  makes it act on the game's own pad polls instead of on video frames. See "Poll-synchronous
  steps" below. Without it a step behaves exactly as it always did.
- **Block or loop.** `block = "name"` runs a `[[block]]` (a named list of steps) once. Add
  `until`, `max_iter` and `timeout` and it repeats until the condition holds; see Loops and
  blocks below. An inline `[[step.body]]` list does the same without a name.
- **Checkpoint.** `checkpoint = "name"` captures the frame and runs the step's
  asserts. `golden = false` skips the golden comparison (animated or
  timing-dependent frames still get liveness and matrix checks).
- **Golden on some hardware only.** `golden_on = ["real", "mister"]` on a checkpoint compares
  the golden only on those hardware models, spelled as `--hardware` spells them. Absent means
  every model. On any other model the golden compare is skipped; the step still waits,
  presses and runs every assert, and the render matrix still runs (it compares the renderers
  with each other, not with the golden). Each skipped golden prints a `SKIPPED` line naming
  the journey, the checkpoint and the reason, and the summary line counts them apart from
  passes: `82 checks: 80 pass, 0 fail, 2 golden skipped (hardware)`. A skip is never a pass.
  A listed name is parsed like a `--hardware` spec and the whole model is compared (console,
  `gpu-irq`, `seed`; `trace` is ignored), so aliases match (`fpga` is `mister`) and plain
  `mister` means `mister,gpu-irq=exact` only: it does not cover `mister,gpu-irq=never`,
  which must be written out. An unknown name, an empty list, or `golden = false` beside it is
  a parse error. `bless` runs on `real` and writes a golden only for a checkpoint whose list
  includes `real`.

  **When it may be used:** only when the picture is proven unreachable on that model (for
  example a core that presents the scene at a parity the golden was not built at), never to
  hide a difference that is a bug. Name the proof in a comment next to the field. If the
  difference is a program fault, fix the program or leave the failure visible.
- **Asserts.** `[[step.assert]]` tables, also usable on a step with no
  checkpoint.

| kind | passes when |
|---|---|
| `presenting` | the display showed a new frame in at least `min_changes` of the last `window` ticks (buffer flip or changed pixels): catches freezes |
| `not_flat` | no single colour covers more than `max_dominant` (0.98) of the frame: catches black-screen hangs |
| `pc_not_stuck` | at least `min_distinct` (24) 16-byte code lines executed over the last `window` ticks: catches a loop |
| `audio` | the SPU output peaked at `min_peak` or more over the last `window` ticks |
| `pixels` | `min_count` / `max_count` pixels of `color` (within `color_tol`) in `region`: a HUD heart, a cursor, a countdown digit |
| `frame_diff` | the share of pixels that differ from an earlier checkpoint (`from`) is within `min_changed` / `max_changed`: "nothing moved", "the screen changed" |
| `flat`, `dark`, `not_dark` | the frame is one colour or dark: anchors for cuts to black between scenes |
| `ram` | a word at `sym` (or `addr`) plus `offset` satisfies `op` (`eq ne lt le gt ge between zero nonzero`) and `value`; `size` 1, 2 or 4, `signed`, and `each = { count, stride }` for arrays, all elements must hold |
| `expr` | an integer expression over RAM reads is not 0: `expr = "i32(FOE_DX) < 0 && abs(i32(FOE_DX)) < 14 * 65536"`; see Expression conditions below |

Any assert takes `expect_fail = true` and a `note`.

`ram` reads emulated main RAM without disturbing timing. Symbols resolve by
exact name or by `::` path suffix against an ELF symbol table (legacy Rust
mangling is undone), an lld map, or an `address name` list. An unresolved
symbol fails the assert with the reason.

### Expression conditions

A `ram` condition compares one word with a constant. When a journey needs "the nearest foe is
in reach", "a window is open" or "the boss is winding up on my left", do not compile that
logic into the guest: publish the raw values (positions, hit points, timers, phases) and let
the gate derive the rest. `kind = "expr"` evaluates a small integer expression over main RAM
and passes when the value is not 0. It works wherever `ram` does: `[[step.assert]]`,
`wait_until` and `hold_until`.

```toml
[step.hold_until]               # walk left until no False Knight attack threatens from the left
kind = "expr"
expr = "!(let dx = i32(HK_FK_DX), ph = u32(HK_FK_PHASE) in dx < 0 && dx > -14 * 65536 && ph >= 1 && ph <= 2)"
```

The language is integer only (signed 64-bit, wrapping, no float) and deterministic: the same
RAM always gives the same answer, and it never touches emulated time.

| form | meaning |
|---|---|
| `123`, `0x1f_ff` | a number (decimal or hex, `_` allowed). `-5` is the number |
| `+ - * / %` | arithmetic. `/` and `%` truncate toward zero; a zero divisor fails the check |
| `<< >> & \| ^` | shifts (arithmetic, count 0..=63) and bit operations: `(MASK >> u8(PHASE)) & 1` |
| `== != < <= > >=` | comparison, 1 or 0. Not chainable: write `a < x && x < b` |
| `! && \|\|` | not, and, or. Short-circuit, so `a && u8(P)` never reads `P` when `a` is 0 |
| `c ? a : b` | choice |
| `abs(e)`, `min(a, b, ...)`, `max(a, b, ...)` | |
| `u8 i8 u16 i16 u32 i32 (address)` | read that width at an address, zero or sign extended. Little endian, unaligned is fine |
| `SYM`, `` `odd.name` `` | a symbol's address (link map, ELF, or a journey `[addr]` entry). Legal only inside a read: `i32(HK_PLAYER_X)`. A bare symbol elsewhere is an error that says so |
| `base[i]` | inside a read of width W, `base + i * W`: `u16(TABLE[3])`, `i32(POS[u8(WHO)])` |
| `let a = e, b = e2 in body` | name a value; each binding sees the earlier ones. Extends as far right as it can, so wrap it in parentheses to negate or combine it |
| `any(i in lo..hi: e)`, `all(...)` | stop at the first hit or miss. Empty range: `any` 0, `all` 1 |
| `count(...)`, `sum(...)`, `min(...)`, `max(...)` | over `lo..hi` (exclusive). Empty range: 0, 0, 2147483647, -2147483648 |

Both bounds of a range are evaluated once, so `0..u32(COUNT)` is fine. At most 8 names (loop
variables and `let`s) are in scope, and one evaluation may run 100,000 loop iterations. Records
(an array of structs) take explicit arithmetic: `i32(ACT + 8 * i + 4)` is field `y` of record
`i` when each record is `x: i32, y: i32`.

Symbols resolve like `ram` asserts, so a missing symbol fails with the same message. A bad
expression is rejected when the journey loads, with the column. An address outside main RAM,
a zero divisor or a loop over budget fails the check with the reason (in a `wait_until`
that is a timeout carrying the reason). Failures and passes list the first reads behind the
value: `value = 0 (reads: HK_FK_DX=-65536, HK_FK_PHASE=0)`.

Cost: the expression is parsed and bound to addresses once per run and then walked as a tree
at each poll. A single comparison takes about 12 ns, a threat check over two words about 40 ns,
and the strike sense below over a full 32 slot table (about 6 reads a slot) about 4 µs, on an
M-series Mac (`cargo test --release -p psoxide-gate expr_cost -- --ignored --nocapture`). A tick of
emulation takes about 4 ms, and `hold_until` and `wait_until` poll once a tick, so ten such
senses cost well under 1%. Rewriting the 81 conditions of an HK walk (59 holds and 22 waits) from `ram` to `expr` left every
tick's cycle and instruction counts identical and the wall time within run-to-run noise.

#### Worked example: a walker sense as an expression

hk-psx publishes `HK_WALK_STRIKE_LEFT` so a walk script can write
"hold left until `HK_WALK_STRIKE_LEFT == 0`" (a reaction that costs nothing when there is no
foe). The guest computes it every tick from its private actor table with about 2 KB of code.
With the actor positions published as a raw table, the gate computes it instead:

```text
guest: HK_ACT[32] of { x: i32, y: i32 }, x = 0x7fffffff when the slot is not a live foe in the
       scene; HK_PLAYER_X, HK_PLAYER_Y (already there); HK_NAIL_BUSY (already there)

strike left =
  u32(HK_NAIL_BUSY) == 0 &&
  any(i in 0..32:
    let ax = i32(HK_ACT + 8 * i),
        dx = ax - i32(HK_PLAYER_X),
        dy = i32(HK_ACT + 8 * i + 4) - i32(HK_PLAYER_Y)
    in ax != 2147483647 && dx < 0 && abs(dx) <= 3 * 65536 + 13107
       && dy >= -(2 * 65536 + 26214) && dy <= 65536 + 39321)
```

The `hold_until` is the negation, `!( ... )`, so it ends at once when no foe is in the swing
box. The same shape gives strike right (`dx >= 0`), the overhead swing, the jump strike, "a
foe is near" (Focus is unsafe), the live count (`count(i in 0..32: ax != ...)`) and the walk
gap to the nearest foe (`min(i in ...: cond ? max(abs(dx) - 3 * 65536, 0) : 2147483647)`,
2147483647 meaning none). tools/psoxide-gate/src/expr.rs checks these against the Rust they
replace over 3000 random tables, edge values included.

A sense that only needs words the guest already publishes needs no guest change at all. The
planned "False Knight threat from the left" is `HK_FK_DX` (Q16, 2147483647 when there is no
boss) and `HK_FK_PHASE` (1 winding up, 2 attacking):

```text
let dx = i32(HK_FK_DX), ph = u32(HK_FK_PHASE) in
dx < 0 && dx > -14 * 65536 && ph >= 1 && ph <= 2
```

A Rust struct has no stable layout, so a table of private structs cannot be indexed from
outside; publish the few raw fields a condition needs as a plain array, or give the type
`#[repr(C)]` and a symbol. (Reading DWARF member offsets would remove that step; see Known
gaps.)

### Loops and blocks

A journey that plays a closed loop (shoot until nothing is alive, push until the door opens)
should not write the loop out once per pass: a 20 enemy fight unrolled into straight steps
was a 42 MB journey file. A loop step repeats a list of steps until a condition holds, with a
hard bound on both the passes and the time.

```toml
[[block]]                       # a named list of steps, written once, referenced by name
name = "fight_round"
[[block.step]]
lstick = [128, 128]
press = ["cross"]
hold_until = { kind = "expr", expr = "u8(PROP_HEALTH[i32(TARGET)]) == 0" }
timeout = 60
[[block.step]]
wait = 6

[[step]]
label = "fight"
block = "fight_round"           # or an inline body: [[step.body]] (and [[step.body.body]] ...)
until = { kind = "expr", expr = "count(i in 0..128: u8(PROP_KIND[i]) == 2 && u8(PROP_HEALTH[i]) > 0) == 0" }
max_iter = 40                   # required, 1..=1000000
timeout = 6000                  # required, ticks for the whole loop
```

| key | meaning |
|---|---|
| `block` | name of a `[[block]]` whose steps are the body. Without `until` the block runs once (reuse, no loop), and `max_iter` and `timeout` are not allowed |
| `body` | inline steps (`[[step.body]]`), the other way to give a loop its body. Needs `until` |
| `when` | a guard of any `wait_until` kind, tested once when the step is reached: false skips the step at no cost in ticks. With `until` it decides whether the loop starts. `body` with `when` and no `until` is an inline run-once block |
| `until` | a condition of any `wait_until` kind (`ram`, `expr`, `pixels`, `flat`, `not_flat`, `dark`, `not_dark`) |
| `max_iter` | most passes. The condition is tested before every pass and once after the last, so `until` already true runs the body zero times, and holding after exactly `max_iter` passes is a success. Still false after them aborts the journey |
| `timeout` | ticks the whole loop may take, inner loops and waits included. The tick that would exceed it is refused, so a body stops mid-pass |

Rules:

- Loops nest to 8 levels (blocks and inline bodies each count one). A block may call other
  blocks but not itself, directly or through others. An outer loop's `timeout` keeps bounding
  every loop inside it, whatever their own limits are.
- A body or block may hold input steps, `wait`, `wait_until`, `hold_until` and further loops.
  It may not hold a `checkpoint`, an assert, a card action or a tape: a body repeats, and a
  golden is one frame per name. Check state after the loop, with an assert on the next step.
  A step with `block` or `body` takes no input, wait or assert of its own.
- A loop only stops on its condition, `max_iter` or `timeout`. Use `when` for "do this only if
  the target is there"; a `hold_until` or `wait_until` whose condition already holds also ends
  at once, so most per-target guards need nothing more.
- Determinism is unchanged: the same guest gives the same ticks. The `step` column of
  `--tick-log` is the top-level step number, so a whole loop is one step there, and a journey
  without loops gives the same log as before.

An abort names where it happened and keeps the frozen frame in the report, like a
`wait_until` timeout: ``step 7 `fight`: loop timed out after 6000 ticks at iteration 12 of at
most 40 (value = 1 (reads: ...))``, or ``step 7 `fight`: loop still false after max_iter 40
iterations``.
A failure inside the body names the nested step: `step 7, iteration 12, step 3: hold_until
timed out ...`; its frame is saved as `step 7.i12.3`. The loop sites in the `loops` group are
named by path: ``step 7 `fight` > step 3 `kill```.

### Poll-synchronous steps

A gate tick is one video frame. A game that reads the pad once per simulation tick (HL, HK, OoT)
ticks in bursts of one to four frames when a frame runs long, so what a per-frame look at the
game sees depends on the CD and render phase: `hold_until` ended a stick leg one tick early or
late depending on the boot, and a pad set between two ticks of the gate could land between the
two button bytes of a poll (the d-pad byte before it, the face-button byte after it), so the
game read Square a tick before Up. `sync = "poll"` removes both:

```toml
[[step]]                       # walk forward until x >= 512, judged once per pad poll
sync = "poll"
lstick = [128, 0]
hold_until = { kind = "expr", expr = "i32(PLAYER_X) >= 512" }
timeout = 600                  # ticks (video frames), as ever
```

- A poll starts when the pad takes the command byte of a port-1 poll (0x42); the gate stops the CPU
  on that instruction, before any button byte is exchanged. The game's state is then what its last
  simulation tick left and the poll about to be read is the one that tick will act on. A step
  starts on a poll start: at once if the previous step ended on one, else on the next. Its pad is
  set there, whole (no poll can read the d-pad byte of the old pad and the face-button byte of the
  new one), and that very poll is the first to read it.
- `hold` and `wait` count completed polls, not frames (a game that polls once per simulation
  tick: sim ticks). A poll the game rejects and asks for again starts twice and completes once;
  it counts once, and the pad set on its first start serves the retry. `hold_until` and `wait_until` read guest RAM (`ram` and `expr` only) as each poll starts
  and end on the poll that satisfied them; the pad is released on that poll, so a leg ends with no
  tick of delay (a per-frame look ends it with none or one, by phase). A following synchronous
  step starts on the same poll, so a chain of legs has no poll between them, and the game's
  reaction does not depend on which frame of a burst the gate happened to look at.
- A tape with `sync = "poll"` starts on a poll start (a rebased one counts from the polls done by
  then, so its first sample is read by that very poll) and ends on the start of the poll after the one
  that read its last sample.
- `timeout` stays in ticks and is a bound only. A condition that never holds at a poll fails;
  there is no last look between polls.
- A step without `sync` (or with `sync = "frame"`) first finishes the tick a synchronous step left
  open, then runs as before; a journey with no `sync` runs the same instructions, ticks and
  `--tick-log` rows as without the feature (the emulated machine is not touched: the gate only
  stops the CPU at a poll and resumes it, which the tape player already did).
- A synchronous step must be reachable by a game that polls: a game that never polls the pad
  fails the step at `timeout` (or the journey at `max_ticks`).
- A condition that holds for many ticks (`SIM_NOW < 64`) ends the step at the first poll that sees
  it; anchor a chain on a condition that becomes true at one moment (a map id, a counter reaching
  a value) when the poll it ends on must be the same on every boot.

Games differ in polls per simulation tick: measure with `--tick-log` (`polls` column) against the
game's own tick counter before relying on `hold`/`wait` counts. HL and HK poll once per simulation
tick.

Two diagnostics go with it. `--tick-log-polls` (with `--tick-log`) writes one row per poll start
instead of one per tick: the state each simulation tick is about to act on, so two runs of the same
journey under different boot phases compare row for row (a retried poll adds a row with the same
`polls` value). `--audit-pad` judges every completed port-1 poll against the pad states set while it
ran and fails the journey on a button word that is none of them (a d-pad byte from one state and a
face-button byte from another); it works on any journey, with or without `sync`.

The report ends with a `loops` group: one check per loop site with the iterations of each run
(an inner loop runs once per outer pass), the total, the limit and the ticks spent. Read it
when a gauntlet starts taking more passes than it did.

Cost: a pass costs only what its steps cost; an `until` is polled once per pass, not per tick.

### Checkpoint rules of thumb

- Take goldens at still moments: menus, panels, a held pose. Animated scenes
  depend on exact load and boot timing; take liveness and matrix checks there.
- Anchor on the screen, not the clock, wherever a load or cutscene precedes the
  checkpoint (`dark` then `not_dark`).
- Assert what a person would notice: the HUD is there, the countdown shows,
  nothing moves while it should hold, the game is still presenting.
- Give every checkpoint `presenting` and `not_flat` unless it is meant to be
  still or black.

## Goldens

CPU frame at native resolution, PNG, under `tests/golden/<name>/`, a few tens of
kilobytes each. `psoxide-gate bless <game>` runs the journey, refuses if any
assert (not golden, not matrix) failed unless `--force`, writes the PNGs, and
prints new / changed / unchanged per checkpoint with the diff statistics. The
review report beside it shows old golden, new frame and exact magenta difference. Commit the
PNGs with the change that caused them.

A golden belongs to one build. A different build that changes pixels (a
fidelity round, a perf change that shifts load times) fails its goldens until
re-blessed, which is the point. `--golden-dir` reads or writes another folder,
for checking an older disc against its own goldens.

## Known gaps

- **Stack-resident state has no symbol.** `ram` asserts need an address.
  Statics have one in the ELF or link map; a struct that lives on `main`'s
  stack (NitroXide's whole match state) does not. See NitroXide's journey for
  how it is located. Long-term fix: give gate-visible state a named static, or
  teach the gate to read DWARF member offsets (`gimli` and `object` are already
  in the dependency cache).
- **Port 2 is implemented and parsed, but no journey drives it yet.** WipEout's
  2-player split and NitroXide's versus mode need a `pad2` journey; the harness
  has what they need (`pad2`, `port`, `[step.other]`).
- **Audio is a level check.** `audio` proves sound is playing, not that it is
  the right sound.
- **GUI-only paths.** Window sizing, the egui chrome and real-time pacing are
  not exercised; the gate runs the emulation and the hardware renderer's draw,
  not the window.
- **No journey yet** for most of the fleet. `psoxide-gate list` shows which.

## Card save journeys

A save journey can boot a raw 131,072-byte card through `card_fixture =
{ path = "tests/cards/save.mcd", sha256 = "..." }`. Supply the complete SHA256
of that exact fixture. The source file is only read. A missing, shortened or
changed fixture aborts; the gate never falls back to a fresh card.

Set `card_observe = true` to observe real guest card traffic one instruction
at a time while a card transaction is active. `card_irq_ack` requires an
observed interrupt vector entry and return spanning an entire actual card ACK
pulse. The report includes IRQ and ACK cycle spans, EPC, command, frame, byte
count and CTRL. No IRQ is injected and card timing is unchanged. A journey
whose save never overlaps an IRQ fails this assertion, so choose a recorded
route that exercises the overlap. Ordinary journeys keep their usual batching.

A step with `tape = "tests/tapes/save.pxtape"` plays a poll-bound tape through
the guest's normal pad interface, ending after all samples have been consumed.
Video-frame tapes and empty tapes are rejected. Playback is bounded by
`max_ticks` and a 3600-tick default step limit (`timeout` overrides it).
By default the tape keeps its recorded absolute `start_poll`. Set
`tape_rebase = true` on the tape step to play sample zero at the current
completed port-1 poll after earlier journey steps. This requires a tape and
does not change its bytes. The report records its SHA256, recorded and
effective start polls, sample count and end poll. Both modes reject an end
poll that overflows. The final sample remains live through the remainder of
its route tick, then both pads are released after completion or timeout.

Card actions need their own steps:

```toml
[[step]]
card = { action = "snapshot" }
[[step]]
card = { action = "reboot" }
[[step]]
tape = "tests/tapes/save.pxtape"
card = { action = "power_cut", command = 87, byte_index = 70, occurrence = 3, timeout = 1800 }
```

`snapshot` persists the current card. `reboot` persists and syncs it, reads it
back, and boots a new CPU/bus with those bytes. `power_cut` plays its optional
tape, or holds its optional buttons, until the selected command occurrence
accepts the requested byte, then persists and reboots immediately. The command
occurrence is counted from the start of that step, not the boot. The trigger
must occur within its timeout or the journey aborts. Write command 87 uses
accepted byte counts 7..134 for data and 135 for the checksum that commits a
sector in the model. The model accepts bytes at transfer start, so this is a
protocol interruption boundary, not an analog power-loss simulation.

Each action writes a new `cards/card-step-NNN.mcd` under the journey's report
folder. Existing files are refused, so use a new report directory for each run.
The HTML links the exact images and their full hashes. Reboot preserves the
journey's total tick budget, resets CPU/bus history, clears pads and recreates
the hardware renderers. Follow it with a normal load route and RAM assertions
for the selected save, game state and error counters. A card's committed sector
count alone cannot prove the guest finished its save.

`card_writes` checks successful sector commits in the card's recent protocol
events (up to 256 events), with `min_count` defaulting to 1. `card_unchanged`
compares the complete live card with the initial journey fixture. Always pair
these transport checks with guest save/load assertions. Early, middle and
pre-checksum cuts should retain the previous valid save; a cut after publishing
the new directory entry may load the complete new save. Check that exact
outcome through the game, and retain a live-ACK guest as a negative control for
`card_irq_ack` plus guest save success. Fault-only journeys may use `--no-hw`;
they supplement the normal strict visual journey and its reviewed contacts.

For a diagnostic IRQ fault, use `card = { action = "irq_during_ack",
command = 82, byte_index = 82, occurrence = 1, ack_lead = 64, timeout = 1800 }`
on a tape or input step, with `card_observe = true`. This raises one VBlank
pending interrupt through the normal interrupt controller before the selected
scheduled ACK. It neither changes ACK width nor guest RAM/PC. The action fails
unless that specific pulse is completely covered by the actual guest IRQ
handler, and reports the injected source/cycle separately from natural overlaps.
Run old and fixed guests with identical emulator binary, execution tier, tape,
card and injection settings. An unrelated overlap elsewhere in the journey
cannot satisfy the injected event's completion check.

## Refresh retained evidence

`psoxide-gate refresh-report captures.toml --out <new-directory>` composes
reports from verified raw captures without starting an emulator. Each
`[[capture]]` record supplies `game`, `title`, `checkpoint`, `tick`, absolute
`bin`, `report`, `cpu`, `hw1`, `hw3` paths and a full SHA256 in the matching
`*_sha256` field. `strict` is the journey's array of native text/HUD rectangles;
`receipt` and `notes` can identify the external artifact binding evidence.
The command validates file hashes, renderer dimensions, the source report's
BIN prefix and checkpoint tick. Historical reports do not record a video-frame
counter, so omit `frame`. Artifact identity must first be verified against the
installed library receipt; a report hash alone does not certify installation.
It requires a new output directory and preserves the original reports.
The refreshed report shows SKIP for acceptance and links the original report;
only exact visual counts are recomputed.

`psoxide-gate before-after pair.toml` writes a deterministic review PNG with
one 3x presentation row with readable embedded labels. Set top-level `out` to a new absolute PNG
path; `[before]` and `[after]` each have absolute `image`, full `sha256`, `build`,
`checkpoint`, `mode`, `scale`, and recorded `tick`. Both sides must have matching
checkpoint, mode, scale and image dimensions. Embedded labels and stdout give
the exact changed-pixel count, or `no visible change` with zero. Raw screenshots
remain unmodified. Retain this PNG for every visible landing/library swap and
show it inline with the previous installed and new build identities.

## Frame-time pages

`psoxide-gate run --tick-log PATH` writes one CSV row per emulated vblank of a single journey: bus cycles,
retired instructions, whether the display start flipped (a rendered frame), the journey step, and any guest RAM
words asked for with `--tick-log-ram NAME=SYMBOL+OFFSET,...` (symbols resolve through the journey's `symbols` and
`[addr]`, `NAME=0xADDR` also works). The words are read off the bus, so the run is unchanged, and every row is
flushed, so a killed run keeps its last load. Telemetry columns (`tel_update`, `tel_render`, `tel_present`:
cycles inside the guest's stages) are zero unless the game was built to emit guest telemetry. With no flag the
log costs one branch per tick.

`psoxide-frametime` (tools/psoxide-frametime) turns the CSV into a page:

```sh
psoxide-gate run tests/journey.toml --no-hw -v --tick-log run/ticks.csv \
    --tick-log-ram "$(psoxide-frametime gate-args tests/frametime.toml)" > run/gate.log 2>&1
psoxide-frametime report  tests/frametime.toml run/ticks.csv --gate-log run/gate.log --out run/page
psoxide-frametime compare tests/frametime.toml before/ticks.csv after/ticks.csv --out run/compare
```

`report` writes `data/*.csv` (per-frame log, per-scene summary, loads, worst windows, worst frames, per-step) and
`index.html`: tiles, the frame-time chart, a per-scene table, the slowest ten-second stretches (with the counters
and whether a least-squares fit on them explains the stretch) and the method. `compare` takes two logs of the
same route and draws both on one chart, lined up by journey step so a load that got longer does not shift what
follows, with a per-scene table of mean fps, 1% low and the share of frames over 2 and 3 vblanks. Both logs must
come from the same journey and the same config. The config (`tests/frametime.toml` in the game repo, next to its
journeys) names the tick-log column that holds the scene id (or `[[scene.steps]]` ranges of journey steps for a game whose
scene word is not available), an optional table of scene names, how a load is
told (a column that ticks while the simulation runs, a mode word the game sets for play and loading, or a stall of
N vblanks), and the counters to show (a frame reads the largest value its ticks logged). A route played as several
journey segments gives `report` and `compare` their logs comma separated, in order; the boot and menus of each
segment are not game time. `compare` takes `--names before,after` for the legend.
