//! `cmd_log` → `Vec<HwVertex>` translator.
//!
//! Enhanced-backend lowering of the shared GP0 interpreter stream:
//! packet decoding and state tracking live in [`Interpreter`]; this
//! module turns each [`GpuEvent`] into batched [`HwVertex`] runs for
//! the render pipeline. Quad decomposition, the textured semi-trans
//! two-pass split, sprite UV-wrap chunking, GP0 line quad-expansion
//! and the wireframe debug mode are all enhanced-path concerns and
//! stay here.
//!
//! Events this backend does not draw (VRAM copies) are skipped; the
//! interpreter has still updated the GP0 state so later primitives
//! observe the right tpage / draw area.

use crate::decode::{decode_tint, is_raw_texture, is_semi_trans, rgb24_to_bgr15};
use crate::hazard::{sampled_areas, Area, TileSet};
use crate::interpreter::{GpuEvent, Interpreter};
use crate::primitive::BlendMode;
use emulator_core::gpu::GpuCmdLogEntry;

use crate::pipeline::{flags as fbits, BlendKind, HwVertex};

/// Contiguous draw range sharing pipeline state and draw-area clip.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct DrawRun {
    pub kind: BlendKind,
    pub start: u32,
    pub count: u32,
    /// Inclusive PSX-VRAM-space clip rectangle: left, top, right,
    /// bottom. Fill rectangles use the full VRAM clip because GP0
    /// fills ignore draw-area state.
    pub clip: [u16; 4],
}

/// Before the run at index `run` of a translated segment, the renderer must
/// bring `tiles` of the sampler texture up to date from the target: a
/// primitive from that run on samples pixels drawn earlier in the log.
#[derive(Clone, Debug)]
pub(crate) struct Resolve {
    pub(crate) run: usize,
    pub(crate) tiles: TileSet,
}

/// Output of [`Translator::translate`] -- vertices remain in GP0 order
/// and `runs` describes contiguous draw ranges that share pipeline
/// state and draw-area clipping.
pub struct TranslatedFrame<'a> {
    pub vertices: &'a [HwVertex],
    pub runs: &'a [DrawRun],
    /// In run order. Empty unless the segment samples what it drew.
    pub(crate) resolves: &'a [Resolve],
}

impl TranslatedFrame<'_> {
    /// Total vertex count (sum of all batches).
    pub fn total(&self) -> u32 {
        self.vertices.len() as u32
    }
}

/// Vertex and target alpha byte for a pixel whose VRAM bit 15 (the mask /
/// STP bit) is clear, and for one where it is set. The target keeps bit 15 in
/// its alpha so that a pixel resolved back into the sampler texture keeps it
/// (a 0x0000 texel is transparent, 0x8000 is opaque black, and STP selects
/// which texels of a semi-transparent primitive blend). 254 rather than 0 for
/// a set bit keeps the target opaque to anything that composites it.
pub const ALPHA_BIT15_CLEAR: u8 = 0xff;
pub const ALPHA_BIT15_SET: u8 = 0xfe;

/// The CPU's `RAW_TEXTURE_TINT` sentinel -- an 8-bit-per-channel
/// tint of 0x80 is the identity for `modulate_tint`, and the CPU
/// rasterizer reuses that value to mean "raw, don't dither".
const IDENTITY_TINT: u32 = 0x0080_8080;

pub struct Translator {
    interp: Interpreter,
    /// Frontend debug mode mirroring `Gpu::wireframe_enabled`.
    /// Filled polygons become edge strips; rectangles remain filled
    /// to match the CPU rasterizer's debug path.
    wireframe: bool,
    /// Constants of the axis-aligned quad walk for the quad being emitted
    /// (see [`axis_quad_words`]); its halves carry them as `AXIS_UV`.
    axis_quad: Option<[[u32; 4]; 4]>,
    /// The primitive being lowered is a GP0 polygon (triangle or quad), so
    /// its vertices are tagged `fbits::CORNER_SAMPLED`. Set per event in
    /// `process`; rectangles, fills and lines clear it.
    polygon: bool,
    /// The polygon being lowered is an axis-aligned rectangle with integer
    /// corners, which the CPU rasterizer lights as exactly the pixels from
    /// `x0..x1` by `y0..y1`. It is drawn unshifted so that, at any internal
    /// scale, those pixels become exact `S` by `S` blocks; shifting it by half
    /// a pixel (right for a slanted edge) would move a sprite or glyph by half
    /// a pixel and shave its top and left sub-rows. Set per event in `process`.
    sprite_rect: bool,
    /// Internal resolution multiplier of the target this frame is for. Only a
    /// scaled target (above 1) unshifts a sprite rectangle: at 1x the shifted
    /// and unshifted rectangles light the same pixels, and the shifted one
    /// takes the CPU's tie-break on the shared diagonal exactly.
    scale: u32,
    /// Ordered vertex stream for the current frame. This preserves
    /// GP0 command order, which matters for semi-transparency and
    /// overlapping UI primitives.
    flat: Vec<HwVertex>,
    /// Ordered draw runs over `flat`. Adjacent primitives only merge
    /// when their blend kind and draw-area clip match.
    runs: Vec<DrawRun>,
    /// The polygon triangle being lowered: its vertices wait here until the
    /// third arrives (see `push_vertex`).
    pending: [HwVertex; 3],
    pending_len: usize,
    /// Alpha byte of every vertex of the primitive being lowered: bit 15 the
    /// GPU forces into the pixels it writes (GP0(E6h) bit 0; a fill never).
    mask_alpha: u8,
    /// Tiles drawn since the sampler texture last matched the target (see
    /// [`crate::hazard`]). Kept across segments; [`Translator::begin_log`]
    /// clears it when the renderer resyncs the sampler texture.
    drawn: TileSet,
    /// Resolves of the segment being translated, in run order.
    resolves: Vec<Resolve>,
    /// The next vertex starts a new run (one follows a resolve).
    run_break: bool,
}

impl Translator {
    pub fn restore_environment(&mut self, words: [u32; 6]) {
        self.interp.restore_environment(words);
    }

    pub fn new() -> Self {
        Self {
            interp: Interpreter::new(),
            wireframe: false,
            axis_quad: None,
            polygon: false,
            sprite_rect: false,
            scale: 1,
            flat: Vec::with_capacity(4 * 1024),
            runs: Vec::with_capacity(1024),
            pending: [HwVertex::default(); 3],
            pending_len: 0,
            mask_alpha: ALPHA_BIT15_CLEAR,
            drawn: TileSet::default(),
            resolves: Vec::new(),
            run_break: false,
        }
    }

    /// Start a command log: the sampler texture now holds VRAM as it stands,
    /// so nothing drawn is pending.
    pub(crate) fn begin_log(&mut self) {
        self.drawn.clear();
    }

    /// The tiles drawn since the sampler texture last matched the target.
    pub(crate) fn drawn(&self) -> &TileSet {
        &self.drawn
    }

    /// Mark pixels as drawn outside a primitive (a VRAM copy whose source
    /// the sampler texture does not hold yet), so that sampling them resolves
    /// them from the target first.
    pub(crate) fn mark_drawn(&mut self, area: Area) {
        self.drawn.insert(area);
    }

    /// Current draw-env state (area l/t/r/b, offset x/y) for
    /// incremental-replay diagnostics.
    pub fn debug_env(&self) -> (i32, i32, i32, i32, i32, i32) {
        let a = &self.interp.state.draw_area;
        (
            a.left,
            a.top,
            a.right,
            a.bottom,
            self.interp.state.draw_offset_x,
            self.interp.state.draw_offset_y,
        )
    }

    /// Set the internal resolution multiplier the next frames are drawn at.
    pub fn set_internal_scale(&mut self, scale: u32) {
        self.scale = scale.max(1);
    }

    /// Walk `cmd_log`, return the vertex stream for this frame
    /// laid out as one slice per `BlendKind`. The slices borrow
    /// from `self`; copy out before the next call.
    pub fn translate(&mut self, log: &[GpuCmdLogEntry]) -> TranslatedFrame<'_> {
        self.translate_with_wireframe(log, false)
    }

    /// Same as [`Translator::translate`], with the frontend's
    /// wireframe debug flag applied to polygon primitives.
    pub fn translate_with_wireframe(
        &mut self,
        log: &[GpuCmdLogEntry],
        wireframe: bool,
    ) -> TranslatedFrame<'_> {
        self.wireframe = wireframe;
        self.flat.clear();
        self.runs.clear();
        self.resolves.clear();
        self.run_break = false;
        for entry in log {
            self.process(entry);
        }
        TranslatedFrame {
            vertices: &self.flat,
            runs: &self.runs,
            resolves: &self.resolves,
        }
    }

    /// Active blend kind for the *next* primitive about to be
    /// emitted. Mono / shaded primitives always read it via this
    /// helper; textured primitives that set `is_semi_trans` also
    /// route here. `cmd-bit-25` clear → opaque (state's tex blend
    /// mode is irrelevant); set → translate the active tpage's
    /// blend mode into our `BlendKind`.
    fn blend_kind(&self, cmd: u32) -> BlendKind {
        if !is_semi_trans(cmd) {
            return BlendKind::Opaque;
        }
        match self.interp.state.tex_blend_mode {
            BlendMode::Average => BlendKind::Average,
            BlendMode::Add => BlendKind::Add,
            BlendMode::Sub => BlendKind::Sub,
            BlendMode::AddQuarter => BlendKind::AddQuarter,
        }
    }

    /// `fbits::DITHER` while GP0(E1) bit 9 is set, else 0. The CPU
    /// rasterizer dithers Gouraud polygons, lines, and tint-modulated
    /// textured polygons; flat monochrome primitives and raw-texture
    /// primitives are never dithered, so those emitters don't call
    /// this.
    fn dither_flag(&self) -> u32 {
        if self.interp.state.dither {
            fbits::DITHER
        } else {
            0
        }
    }

    fn current_clip(&self) -> [u16; 4] {
        let a = &self.interp.state.draw_area;
        [
            a.left.clamp(0, (crate::target::VRAM_WIDTH - 1) as i32) as u16,
            a.top.clamp(0, (crate::target::VRAM_HEIGHT - 1) as i32) as u16,
            a.right.clamp(0, (crate::target::VRAM_WIDTH - 1) as i32) as u16,
            a.bottom.clamp(0, (crate::target::VRAM_HEIGHT - 1) as i32) as u16,
        ]
    }

    fn push_vertex(&mut self, kind: BlendKind, clip: [u16; 4], mut vertex: HwVertex) {
        if self.polygon && !self.sprite_rect && !self.wireframe {
            vertex.flags |= fbits::CORNER_SAMPLED;
            // Polygon emitters push their triangle's three vertices in a row;
            // hold them until the triangle is complete.
            self.pending[self.pending_len] = vertex;
            self.pending_len += 1;
            if self.pending_len < 3 {
                return;
            }
            self.pending_len = 0;
            let tri = self.pending;
            if clipped_edge_has_tie(
                tri.map(|v| (i32::from(v.pos[0]), i32::from(v.pos[1]))),
                clip,
            ) {
                self.push_triangle_as_spans(kind, clip, tri);
            } else {
                for v in tri {
                    self.push_vertex_raw(kind, clip, v);
                }
            }
            return;
        }
        self.push_vertex_raw(kind, clip, vertex);
    }

    /// Draw a polygon triangle as one exact rectangle per scanline, the
    /// CPU rasterizer's own spans, instead of handing the host its edges.
    ///
    /// The host clips a triangle that reaches outside the target and rebuilds
    /// the clipped edges in f32, so a pixel corner that lies exactly on such an
    /// edge (the CPU's top-left tie rule decides those) can land on the wrong
    /// side. Spans from `tri_raster_setup` are the CPU's coverage by
    /// construction, and an axis-aligned rectangle inside the target has
    /// nothing to clip or round. Attributes still come from the vertex's planes.
    ///
    /// On a scaled target the spans are taken at host resolution instead (see
    /// [`host_sample_spans`]): a neighbouring triangle drawn by the host
    /// covers the host samples of its own side of a shared edge, not whole
    /// PSX pixels, so whole-pixel spans left the other side's samples of the
    /// boundary pixels uncovered (a dotted seam) and covered some twice.
    fn push_triangle_as_spans(&mut self, kind: BlendKind, clip: [u16; 4], tri: [HwVertex; 3]) {
        let v = tri.map(|v| (i32::from(v.pos[0]), i32::from(v.pos[1])));
        let attributes = tri[0].flags & (fbits::PLANE_RGB | fbits::PLANE_UV) != 0;
        let Some(setup) =
            emulator_core::gpu::tri_raster_setup(v, [(0, 0, 0); 3], [(0, 0); 3], attributes)
        else {
            return;
        };
        if self.scale > 1 {
            if let Some(spans) = host_sample_spans(v, self.scale, clip) {
                let scale = self.scale as i32;
                let offset = i32::from(scale == 3);
                let points = v.map(|(x, y)| (x * scale + offset, y * scale + offset));
                for (y, x0, x1) in spans {
                    // A span has lost the original triangle's interpolants.
                    // Rebuild RGB at its two ends for interpolation by the host.
                    // Host positions and UV planes leave pos and uv free here.
                    let endpoint = |x: i32| {
                        let mut vertex = tri[0];
                        if vertex.flags & fbits::PLANE_RGB != 0 {
                            let [r, g, b] = span_rgb_q6(points, &tri, x, y, x0 == x1 - 1);
                            vertex.pos = [r, g];
                            vertex.uv[0] = (i32::from(b) + 32768) as u16;
                        }
                        vertex
                    };
                    let left = endpoint(x0);
                    let right = if x1 == x0 + 1 { left } else { endpoint(x1) };
                    for (x, y) in [
                        (x0, y),
                        (x1, y),
                        (x0, y + 1),
                        (x1, y),
                        (x0, y + 1),
                        (x1, y + 1),
                    ] {
                        let mut vertex = if x == x0 { left } else { right };
                        vertex.planes[3][3] = host_position_word(x, y);
                        self.push_vertex_raw(kind, clip, vertex);
                    }
                }
                return;
            }
        }
        let [left, top, right, bottom] = clip.map(i32::from);
        for (y0, y1, mut lx, ls, mut rx, rs) in setup.parts {
            for y in y0..y1 {
                let x0 = emulator_core::gpu::tri_span_x(lx).max(left);
                let x1 = emulator_core::gpu::tri_span_x(rx).min(right + 1);
                lx += ls;
                rx += rs;
                if y < top || y > bottom || x0 >= x1 {
                    continue;
                }
                let corner = |x: i32, y: i32| {
                    let mut vertex = tri[0];
                    vertex.pos = [x as i16, y as i16];
                    vertex
                };
                for (x, y) in [
                    (x0, y),
                    (x1, y),
                    (x0, y + 1),
                    (x1, y),
                    (x0, y + 1),
                    (x1, y + 1),
                ] {
                    self.push_vertex_raw(kind, clip, corner(x, y));
                }
            }
        }
    }

    fn push_vertex_raw(&mut self, kind: BlendKind, clip: [u16; 4], mut vertex: HwVertex) {
        vertex.color[3] = self.mask_alpha;
        let start = self.flat.len() as u32;
        if let Some(run) = self.runs.last_mut().filter(|_| !self.run_break) {
            if run.kind == kind && run.clip == clip && run.start + run.count == start {
                run.count += 1;
                self.flat.push(vertex);
                return;
            }
        }
        self.run_break = false;
        self.runs.push(DrawRun {
            kind,
            start,
            count: 1,
            clip,
        });
        self.flat.push(vertex);
    }

    fn process(&mut self, entry: &GpuCmdLogEntry) {
        self.pending_len = 0;
        let Some(event) = self.interp.interpret(entry) else {
            return;
        };
        self.mask_alpha = if self.interp.state.mask_set && !matches!(event, GpuEvent::Fill { .. }) {
            ALPHA_BIT15_SET
        } else {
            ALPHA_BIT15_CLEAR
        };
        if !self.drawn.is_empty() {
            self.resolve_sampled_area(&event);
        }
        let first_vertex = self.flat.len();
        self.lower(event);
        self.mark_drawn_vertices(first_vertex);
    }

    /// Before a textured primitive that samples tiles drawn earlier in the
    /// log, end the run and record the resolve of the tiles it meets.
    fn resolve_sampled_area(&mut self, event: &GpuEvent) {
        let extremes = |values: &mut dyn Iterator<Item = i32>| {
            values.fold((i32::MAX, i32::MIN), |(lo, hi), x| (lo.min(x), hi.max(x)))
        };
        let (u, v, clut) = match event {
            // Wireframe draws polygon edges untextured; rectangles stay filled.
            GpuEvent::TexTri { uv, clut, .. } | GpuEvent::ShadedTexTri { uv, clut, .. }
                if !self.wireframe =>
            {
                (
                    extremes(&mut uv.iter().map(|t| i32::from(t.0))),
                    extremes(&mut uv.iter().map(|t| i32::from(t.1))),
                    *clut,
                )
            }
            GpuEvent::TexQuad { uv, clut, .. } | GpuEvent::ShadedTexQuad { uv, clut, .. }
                if !self.wireframe =>
            {
                (
                    extremes(&mut uv.iter().map(|t| i32::from(t.0))),
                    extremes(&mut uv.iter().map(|t| i32::from(t.1))),
                    *clut,
                )
            }
            GpuEvent::TexRect { uv, clut, w, h, .. } => {
                let walk = |start: u8, len: u32, flip: bool| {
                    let (start, len) = (i32::from(start), len.min(256) as i32);
                    // A flipped rectangle counts down from one past its start, as
                    // `push_tex_rect` lowers it.
                    if flip {
                        (start + 2 - len, start + 1)
                    } else {
                        (start, start + len - 1)
                    }
                };
                let state = &self.interp.state;
                (
                    walk(uv.0, *w, state.flip_x),
                    walk(uv.1, *h, state.flip_y),
                    *clut,
                )
            }
            _ => return,
        };
        let mut hit = TileSet::default();
        for area in sampled_areas(&self.interp.state.tpage, clut, u, v) {
            self.drawn.take_into(area, &mut hit);
        }
        if !hit.is_empty() {
            self.resolves.push(Resolve {
                run: self.runs.len(),
                tiles: hit,
            });
            self.run_break = true;
        }
    }

    /// Add every pixel the vertices from `first` on can touch to the drawn set:
    /// their bounding box, widened to whole pixels, inside their clip.
    fn mark_drawn_vertices(&mut self, first: usize) {
        let Some(run) = self.runs.last() else {
            return;
        };
        if first >= self.flat.len() {
            return;
        }
        let scale = self.scale as i32;
        let (mut x0, mut y0, mut x1, mut y1) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
        for v in &self.flat[first..] {
            let w = v.planes[3][3];
            let (lo_x, lo_y, hi_x, hi_y) = if w & crate::pipeline::HOST_POSITION != 0 {
                let (hx, hy) = ((w & 0x7fff) as i32, ((w >> 16) & 0x7fff) as i32);
                (
                    hx.div_euclid(scale),
                    hy.div_euclid(scale),
                    (hx + scale - 1).div_euclid(scale),
                    (hy + scale - 1).div_euclid(scale),
                )
            } else {
                let (x, y) = (i32::from(v.pos[0]), i32::from(v.pos[1]));
                (x, y, x, y)
            };
            x0 = x0.min(lo_x);
            y0 = y0.min(lo_y);
            x1 = x1.max(hi_x);
            y1 = y1.max(hi_y);
        }
        let [left, top, right, bottom] = run.clip.map(i32::from);
        let (x0, y0) = (x0.max(left), y0.max(top));
        let (x1, y1) = (x1.min(right), y1.min(bottom));
        if x0 <= x1 && y0 <= y1 {
            self.drawn
                .insert_pixels(x0 as u32, y0 as u32, x1 as u32, y1 as u32);
        }
    }

    fn lower(&mut self, event: GpuEvent) {
        self.polygon = matches!(
            event,
            GpuEvent::MonoTri { .. }
                | GpuEvent::MonoQuad { .. }
                | GpuEvent::TexTri { .. }
                | GpuEvent::TexQuad { .. }
                | GpuEvent::ShadedTri { .. }
                | GpuEvent::ShadedQuad { .. }
                | GpuEvent::ShadedTexTri { .. }
                | GpuEvent::ShadedTexQuad { .. }
        );
        self.sprite_rect = match &event {
            GpuEvent::MonoQuad { v, .. }
            | GpuEvent::TexQuad { v, .. }
            | GpuEvent::ShadedQuad { v, .. }
            | GpuEvent::ShadedTexQuad { v, .. } => self.scale > 1 && is_axis_rect(*v),
            _ => false,
        };
        // A sprite-shaped quad is drawn unshifted only if the CPU's two
        // triangles agree on every attribute, so that it does not matter which
        // of them owns a pixel on the diagonal (see `quad_attributes_coplanar`).
        if self.sprite_rect && !self.wireframe {
            self.sprite_rect = match &event {
                GpuEvent::ShadedQuad { v, colors, .. } => {
                    quad_attributes_coplanar(*v, Some(colors.map(rgb_of_word)), None)
                }
                GpuEvent::ShadedTexQuad { v, uv, colors, .. } => quad_attributes_coplanar(
                    *v,
                    Some(colors.map(rgb_of_word)),
                    Some(uv.map(|t| (i32::from(t.0), i32::from(t.1)))),
                ),
                GpuEvent::TexQuad { v, uv, .. } => {
                    let uv = uv.map(|t| (i32::from(t.0), i32::from(t.1)));
                    // A shared UV walk also proves agreement on the diagonal.
                    axis_quad_words(*v, uv).is_some()
                        || quad_attributes_coplanar(*v, None, Some(uv))
                }
                _ => true,
            };
        }
        match event {
            GpuEvent::Fill { cmd, x, y, w, h } => self.emit_fill_rect(cmd, x, y, w, h),
            GpuEvent::MonoTri { cmd, v } => self.emit_mono_tri(cmd, v),
            GpuEvent::MonoQuad { cmd, v } => self.emit_mono_quad(cmd, v),
            GpuEvent::TexTri { cmd, v, uv, clut } => self.emit_tex_tri(cmd, v, uv, clut),
            GpuEvent::TexQuad { cmd, v, uv, clut } => self.emit_tex_quad(cmd, v, uv, clut),
            GpuEvent::ShadedTri { cmd, v, colors } => self.emit_shaded_tri(cmd, v, colors),
            GpuEvent::ShadedQuad { cmd, v, colors } => self.emit_shaded_quad(cmd, v, colors),
            GpuEvent::ShadedTexTri {
                cmd,
                v,
                uv,
                colors,
                clut,
            } => self.emit_shaded_tex_tri(cmd, v, uv, colors, clut),
            GpuEvent::ShadedTexQuad {
                cmd,
                v,
                uv,
                colors,
                clut,
            } => self.emit_shaded_tex_quad(cmd, v, uv, colors, clut),
            GpuEvent::MonoRect { cmd, xy, w, h } => {
                self.push_mono_rect(cmd, xy.0, xy.1, w as i32, h as i32)
            }
            GpuEvent::TexRect {
                cmd,
                xy,
                uv,
                clut,
                w,
                h,
            } => self.push_tex_rect(cmd, xy.0, xy.1, w as i32, h as i32, uv, clut),
            GpuEvent::MonoLine { cmd, points } => self.emit_mono_line(cmd, &points),
            GpuEvent::ShadedLine {
                cmd,
                points,
                colors,
            } => self.emit_shaded_line(cmd, &points, &colors),
            // The render path redraws on top of the VRAM-synced
            // target; copies are not lowered here.
            GpuEvent::VramCopy { .. } | GpuEvent::Unhandled { .. } => {}
        }
    }

    // -------- Primitive emitters --------

    fn emit_mono_tri(&mut self, cmd: u32, v: [(i32, i32); 3]) {
        let color = mono_color_rgba8(cmd);
        let kind = self.blend_kind(cmd);
        let [v0, v1, v2] = v;
        if self.wireframe {
            self.push_wire_tri(v0, color, v1, color, v2, color, kind);
        } else {
            self.push_tri(v0, v1, v2, color, kind);
        }
    }

    fn emit_mono_quad(&mut self, cmd: u32, v: [(i32, i32); 4]) {
        let color = mono_color_rgba8(cmd);
        let kind = self.blend_kind(cmd);
        let [v0, v1, v2, v3] = v;
        // Match the CPU rasterizer's split order
        // (`Gpu::draw_monochrome_quad`): lower/right half first, then
        // upper/left, so pixels on the shared diagonal are owned by
        // (v0, v1, v2).
        if self.wireframe {
            self.push_wire_tri(v1, color, v3, color, v2, color, kind);
            self.push_wire_tri(v0, color, v1, color, v2, color, kind);
        } else {
            self.push_tri(v1, v3, v2, color, kind);
            self.push_tri(v0, v1, v2, color, kind);
        }
    }

    fn push_tri(
        &mut self,
        v0: (i32, i32),
        v1: (i32, i32),
        v2: (i32, i32),
        color: [u8; 4],
        kind: BlendKind,
    ) {
        let clip = self.current_clip();
        for v in [v0, v1, v2] {
            self.push_vertex(
                kind,
                clip,
                HwVertex {
                    pos: [v.0 as i16, v.1 as i16],
                    color,
                    uv: [0, 0],
                    flags: 0,
                    tex_window: 0,
                    planes: [[0; 4]; 4],
                },
            );
        }
    }

    fn push_wire_tri(
        &mut self,
        v0: (i32, i32),
        c0: [u8; 4],
        v1: (i32, i32),
        c1: [u8; 4],
        v2: (i32, i32),
        c2: [u8; 4],
        kind: BlendKind,
    ) {
        self.push_line_strip(v0, c0, v1, c1, kind);
        self.push_line_strip(v1, c1, v2, c2, kind);
        self.push_line_strip(v2, c2, v0, c0, kind);
    }

    fn push_line_strip(
        &mut self,
        v0: (i32, i32),
        c0: [u8; 4],
        v1: (i32, i32),
        c1: [u8; 4],
        kind: BlendKind,
    ) {
        if v0 == v1 {
            self.push_pixel_quad(v0, c0, kind);
            return;
        }

        // The CPU debug path plots Bresenham pixels. The HW path is
        // triangle-only, so model each edge as a one-PSX-pixel strip.
        // That keeps the outline visible at any internal scale while
        // avoiding optional wgpu line/polygon-mode features.
        let dx = (v1.0 - v0.0).abs();
        let dy = (v1.1 - v0.1).abs();
        let (ox, oy) = if dx >= dy { (0, 1) } else { (1, 0) };
        let v0b = (v0.0 + ox, v0.1 + oy);
        let v1b = (v1.0 + ox, v1.1 + oy);
        self.push_shaded_tri(v0, c0, v1, c1, v0b, c0, 0, kind);
        self.push_shaded_tri(v1, c1, v1b, c1, v0b, c0, 0, kind);
    }

    /// One PSX pixel as a quad -- two triangles over
    /// `[x, x+1] × [y, y+1]`, which lights exactly the `S × S`
    /// target block at any internal scale.
    fn push_pixel_quad(&mut self, v: (i32, i32), c: [u8; 4], kind: BlendKind) {
        self.push_flat_rect(v, (v.0 + 1, v.1 + 1), c, kind);
    }

    /// The whole pixels of `[min, max)` as two flat triangles, dithered like
    /// every other line primitive when GP0(E1) asks for it.
    fn push_flat_rect(&mut self, min: (i32, i32), max: (i32, i32), c: [u8; 4], kind: BlendKind) {
        let v2 = (max.0, min.1);
        let v3 = (min.0, max.1);
        let dither = self.dither_flag();
        self.push_shaded_tri(min, c, v2, c, v3, c, dither, kind);
        self.push_shaded_tri(v2, c, max, c, v3, c, dither, kind);
    }

    // ----- GP0 lines (0x40..=0x5F) -----

    /// `0x40..=0x47` / `0x48..=0x4F` -- monochrome line / polyline.
    /// Each consecutive point pair is one segment on the console's own
    /// pixel walk ([`Translator::push_walked_line`]). The CPU routes dithered
    /// mono lines through its shaded walker; this backend carries the same
    /// dither through `fbits::DITHER`.
    fn emit_mono_line(&mut self, cmd: u32, points: &[(i32, i32)]) {
        let color = cmd & 0x00ff_ffff;
        let kind = self.blend_kind(cmd);
        for pair in points.windows(2) {
            self.push_walked_line(pair[0], color, pair[1], color, kind);
        }
    }

    /// `0x50..=0x57` / `0x58..=0x5F` -- Gouraud line / polyline. The colour of
    /// every pixel is the CPU walker's own Q12 gradient step.
    fn emit_shaded_line(&mut self, cmd: u32, points: &[(i32, i32)], colors: &[u32]) {
        let kind = self.blend_kind(cmd);
        let n = points.len().min(colors.len());
        for i in 1..n {
            self.push_walked_line(
                points[i - 1],
                colors[i - 1] & 0x00ff_ffff,
                points[i],
                colors[i] & 0x00ff_ffff,
                kind,
            );
        }
    }

    /// One GP0 line segment, pixel for pixel as the console plots it.
    ///
    /// The pixel walk and the colour of each pixel come from
    /// [`emulator_core::gpu::walk_line`], the CPU rasterizer's own DDA, so the
    /// hardware path lights exactly the same pixels at the same colours at
    /// scale 1 and, at the centre of every `S x S` block, at any scale. A
    /// band of triangles (this path's previous construction) sat one pixel
    /// off the walk wherever the DDA's half-pixel tie breaks the other way.
    /// Pixels that are adjacent and the same colour join into one rectangle,
    /// so a straight run costs one quad, not one per pixel. A walk never
    /// plots a pixel twice, so a semi-transparent line blends each pixel once,
    /// as the CPU does (polyline joints, where two segments share their end
    /// pixel, blend twice on both).
    ///
    /// At internal scales above 1 the line steps like the console's, in
    /// whole native pixels, rather than being smoothed.
    fn push_walked_line(
        &mut self,
        v0: (i32, i32),
        c0: u32,
        v1: (i32, i32),
        c1: u32,
        kind: BlendKind,
    ) {
        let mut rects: Vec<LineRect> = Vec::new();
        emulator_core::gpu::walk_line(v0, v1, c0, c1, |x, y, rgb| {
            if let Some(last) = rects.last_mut() {
                if last.extend(x, y, rgb) {
                    return;
                }
            }
            rects.push(LineRect::new(x, y, rgb));
        });
        for r in rects {
            let c = [r.rgb[0], r.rgb[1], r.rgb[2], 0xff];
            self.push_flat_rect((r.x0, r.y0), (r.x1 + 1, r.y1 + 1), c, kind);
        }
    }

    // ----- Phase 2: textured tris + quads -----

    /// `0x24..=0x27` -- textured triangle. The interpreter has
    /// already applied uv1's tpage half to the state.
    fn emit_tex_tri(&mut self, cmd: u32, v: [(i32, i32); 3], uv: [(u8, u8); 3], clut: (u32, u32)) {
        let [v0, v1, v2] = v;
        let [uv0, uv1, uv2] = uv;
        let prim_flags = self.tex_prim_flags(cmd, clut, true);
        let color = tex_tint(cmd);
        let kind = self.blend_kind(cmd);
        if self.wireframe {
            self.push_wire_tri(v0, color, v1, color, v2, color, BlendKind::Opaque);
        } else {
            self.push_tex_tri_psx(
                v0,
                uv16(uv0),
                v1,
                uv16(uv1),
                v2,
                uv16(uv2),
                color,
                prim_flags,
                kind,
            );
        }
    }

    /// `0x2C..=0x2F` -- textured quad. Decomposes to two triangles
    /// using the same winding/order the CPU rasterizer's
    /// `draw_textured_quad` uses (`v1,v3,v2` then `v0,v1,v2`), so
    /// semi-trans / mask behaviour stays pixel-equivalent.
    fn emit_tex_quad(&mut self, cmd: u32, v: [(i32, i32); 4], uv: [(u8, u8); 4], clut: (u32, u32)) {
        let [v0, v1, v2, v3] = v;
        let [uv0, uv1, uv2, uv3] = uv;
        let prim_flags = self.tex_prim_flags(cmd, clut, true);
        let color = tex_tint(cmd);
        let kind = self.blend_kind(cmd);

        if self.wireframe {
            self.push_wire_tri(v1, color, v3, color, v2, color, BlendKind::Opaque);
            self.push_wire_tri(v0, color, v1, color, v2, color, BlendKind::Opaque);
        } else {
            // The CPU draws a flat quad laid out as a sprite with its own
            // walker, and drops the whole quad when either half is too big.
            let uv_i = |t: (u8, u8)| (i32::from(t.0), i32::from(t.1));
            let axis = axis_quad_words(
                [v0, v1, v2, v3],
                [uv_i(uv0), uv_i(uv1), uv_i(uv2), uv_i(uv3)],
            );
            if axis.is_some()
                && (triangle_exceeds_hw_extent(v1, v3, v2)
                    || triangle_exceeds_hw_extent(v0, v1, v2))
            {
                return;
            }
            self.axis_quad = axis;
            self.push_tex_tri_psx(
                v1,
                uv16(uv1),
                v3,
                uv16(uv3),
                v2,
                uv16(uv2),
                color,
                prim_flags,
                kind,
            );
            self.push_tex_tri_psx(
                v0,
                uv16(uv0),
                v1,
                uv16(uv1),
                v2,
                uv16(uv2),
                color,
                prim_flags,
                kind,
            );
            self.axis_quad = None;
        }
    }

    /// Pack the per-primitive state setter bits + vertex flags
    /// `bits` into the format the shader expects. `clut` is in
    /// PSX VRAM pixels.
    fn tex_prim_flags(&self, cmd: u32, clut: (u32, u32), flat_tint: bool) -> u32 {
        let tp = &self.interp.state.tpage;
        let depth = tp.tex_depth;
        let mut flags = fbits::TEXTURED;
        flags |= fbits::pack_tpage(tp.tpage_x, tp.tpage_y, depth);
        flags |= fbits::pack_clut(clut.0, clut.1);
        if is_raw_texture(cmd) {
            flags |= fbits::RAW_TEXTURE;
        } else if !(flat_tint && cmd & 0x00ff_ffff == IDENTITY_TINT) {
            // Flat-tint prims: the CPU gates on
            // `tint != RAW_TEXTURE_TINT`, and that sentinel is literally
            // (0x80, 0x80, 0x80) -- so an identity-tinted non-raw prim
            // takes the same undithered path a raw one does. Match it,
            // or every unmodulated sprite dithers here and not there.
            // Shaded-textured prims carry per-vertex tints and have no
            // such sentinel: the CPU gates on `!raw && dither` alone.
            flags |= self.dither_flag();
        }
        // Textured semi-transparency is not a flag: it is split into an opaque
        // non-STP pass and a blended STP-only pass at emission time, each in
        // the pipeline of its blend kind.
        flags
    }

    fn tex_window_word(&self) -> u32 {
        let tp = &self.interp.state.tpage;
        (tp.tex_window_mask_x & 0xff)
            | ((tp.tex_window_mask_y & 0xff) << 8)
            | ((tp.tex_window_off_x & 0xff) << 16)
            | ((tp.tex_window_off_y & 0xff) << 24)
    }

    fn push_tex_tri_psx(
        &mut self,
        v0: (i32, i32),
        uv0: (u16, u16),
        v1: (i32, i32),
        uv1: (u16, u16),
        v2: (i32, i32),
        uv2: (u16, u16),
        color: [u8; 4],
        prim_flags: u32,
        kind: BlendKind,
    ) {
        // Match the CPU rasterizer and PS1 per-triangle extent rejection.
        // Quad halves are checked independently. Textured rectangles reach
        // this helper only after splitting into at most 256-pixel UV spans.
        if triangle_exceeds_hw_extent(v0, v1, v2) {
            return;
        }
        if kind == BlendKind::Opaque {
            self.push_tex_tri(v0, uv0, v1, uv1, v2, uv2, color, prim_flags, kind);
            return;
        }

        // Textured PS1 semi-transparency is per texel: cmd-bit semi-trans
        // enables blending only for sampled texels whose bit 15 is set.
        // Fixed-function blending is per draw, so emit the primitive twice:
        // solid texels first, then STP texels through the requested blend.
        self.push_tex_tri(
            v0,
            uv0,
            v1,
            uv1,
            v2,
            uv2,
            color,
            prim_flags | fbits::TEX_OPAQUE_PASS,
            BlendKind::Opaque,
        );
        self.push_tex_tri(
            v0,
            uv0,
            v1,
            uv1,
            v2,
            uv2,
            color,
            prim_flags | fbits::TEX_SEMI_PASS,
            kind,
        );
    }

    fn push_tex_tri(
        &mut self,
        v0: (i32, i32),
        uv0: (u16, u16),
        v1: (i32, i32),
        uv1: (u16, u16),
        v2: (i32, i32),
        uv2: (u16, u16),
        color: [u8; 4],
        prim_flags: u32,
        kind: BlendKind,
    ) {
        let clip = self.current_clip();
        let tex_window = self.tex_window_word();
        // A polygon's texture coordinates are the CPU's plane; a rectangle's
        // are an exact one-texel step the host interpolates without error.
        let (prim_flags, planes) = if let Some(axis) = self.axis_quad {
            (prim_flags | fbits::AXIS_UV, axis)
        } else if self.polygon && !self.wireframe {
            let uv_i = |uv: (u16, u16)| (i32::from(uv.0), i32::from(uv.1));
            let Some(planes) = attribute_planes(
                [v0, v1, v2],
                [(0, 0, 0); 3],
                [uv_i(uv0), uv_i(uv1), uv_i(uv2)],
            ) else {
                return;
            };
            (prim_flags | fbits::PLANE_UV, planes)
        } else {
            (prim_flags, [[0; 4]; 4])
        };
        let make = |v: (i32, i32), uv: (u16, u16)| HwVertex {
            pos: [v.0 as i16, v.1 as i16],
            color,
            uv: [uv.0, uv.1],
            flags: prim_flags,
            tex_window,
            planes,
        };
        self.push_vertex(kind, clip, make(v0, uv0));
        self.push_vertex(kind, clip, make(v1, uv1));
        self.push_vertex(kind, clip, make(v2, uv2));
    }

    // ----- Phase 3: shaded (Gouraud) tris + quads -----

    /// `0x30..=0x33` -- Gouraud-shaded triangle. The fragment shader
    /// interpolates `color` linearly across the tri; we just push
    /// three different vertex colours.
    fn emit_shaded_tri(&mut self, cmd: u32, v: [(i32, i32); 3], colors: [u32; 3]) {
        let kind = self.blend_kind(cmd);
        let [v0, v1, v2] = v;
        let [c0, c1, c2] = colors.map(mono_color_rgba8);
        if self.wireframe {
            self.push_wire_tri(v0, c0, v1, c1, v2, c2, kind);
        } else {
            self.push_shaded_tri(v0, c0, v1, c1, v2, c2, self.dither_flag(), kind);
        }
    }

    /// `0x38..=0x3B` -- Gouraud-shaded quad.
    fn emit_shaded_quad(&mut self, cmd: u32, v: [(i32, i32); 4], colors: [u32; 4]) {
        let kind = self.blend_kind(cmd);
        let [v0, v1, v2, v3] = v;
        let [c0, c1, c2, c3] = colors.map(mono_color_rgba8);
        if self.wireframe {
            self.push_wire_tri(v1, c1, v3, c3, v2, c2, kind);
            self.push_wire_tri(v0, c0, v1, c1, v2, c2, kind);
        } else {
            let dither = self.dither_flag();
            self.push_shaded_tri(v1, c1, v3, c3, v2, c2, dither, kind);
            self.push_shaded_tri(v0, c0, v1, c1, v2, c2, dither, kind);
        }
    }

    /// `0x34..=0x37` -- Gouraud + textured triangle.
    fn emit_shaded_tex_tri(
        &mut self,
        cmd: u32,
        v: [(i32, i32); 3],
        uv: [(u8, u8); 3],
        colors: [u32; 3],
        clut: (u32, u32),
    ) {
        let [v0, v1, v2] = v;
        let [uv0, uv1, uv2] = uv;
        let [c0, c1, c2] = colors.map(mono_color_rgba8);
        let prim_flags = self.tex_prim_flags(cmd, clut, false);
        let kind = self.blend_kind(cmd);
        if self.wireframe {
            self.push_wire_tri(v0, c0, v1, c1, v2, c2, BlendKind::Opaque);
        } else {
            self.push_tex_tri_shaded_psx(
                v0,
                uv16(uv0),
                c0,
                v1,
                uv16(uv1),
                c1,
                v2,
                uv16(uv2),
                c2,
                prim_flags,
                kind,
            );
        }
    }

    /// `0x3C..=0x3F` -- Gouraud + textured quad.
    fn emit_shaded_tex_quad(
        &mut self,
        cmd: u32,
        v: [(i32, i32); 4],
        uv: [(u8, u8); 4],
        colors: [u32; 4],
        clut: (u32, u32),
    ) {
        let [v0, v1, v2, v3] = v;
        let [uv0, uv1, uv2, uv3] = uv;
        let [c0, c1, c2, c3] = colors.map(mono_color_rgba8);
        let mut prim_flags = self.tex_prim_flags(cmd, clut, false);
        // A sprite-shaped quad is 2D content, and 2D content enlarges as the
        // console's pixels: its colour gradient (a sheen over text) steps per
        // native pixel instead of smoothing across the sub-pixels.
        if self.sprite_rect {
            prim_flags |= fbits::PIXEL_COLOUR;
        }
        let kind = self.blend_kind(cmd);
        if self.wireframe {
            self.push_wire_tri(v1, c1, v3, c3, v2, c2, BlendKind::Opaque);
            self.push_wire_tri(v0, c0, v1, c1, v2, c2, BlendKind::Opaque);
        } else {
            self.push_tex_tri_shaded_psx(
                v1,
                uv16(uv1),
                c1,
                v3,
                uv16(uv3),
                c3,
                v2,
                uv16(uv2),
                c2,
                prim_flags,
                kind,
            );
            self.push_tex_tri_shaded_psx(
                v0,
                uv16(uv0),
                c0,
                v1,
                uv16(uv1),
                c1,
                v2,
                uv16(uv2),
                c2,
                prim_flags,
                kind,
            );
        }
    }

    fn push_shaded_tri(
        &mut self,
        v0: (i32, i32),
        c0: [u8; 4],
        v1: (i32, i32),
        c1: [u8; 4],
        v2: (i32, i32),
        c2: [u8; 4],
        prim_flags: u32,
        kind: BlendKind,
    ) {
        let clip = self.current_clip();
        // Only a GP0 polygon follows the CPU's plane; the line and wireframe
        // bands that share this helper are the host's own shapes.
        let mut planes = [[0; 4]; 4];
        let mut prim_flags = prim_flags;
        if self.polygon && !self.wireframe {
            let rgb = |c: [u8; 4]| (i32::from(c[0]), i32::from(c[1]), i32::from(c[2]));
            let Some(p) = attribute_planes([v0, v1, v2], [rgb(c0), rgb(c1), rgb(c2)], [(0, 0); 3])
            else {
                return;
            };
            planes = p;
            prim_flags |= fbits::PLANE_RGB;
        }
        let make = |v: (i32, i32), c: [u8; 4]| HwVertex {
            pos: [v.0 as i16, v.1 as i16],
            color: c,
            uv: [0, 0],
            flags: prim_flags,
            tex_window: 0,
            planes,
        };
        self.push_vertex(kind, clip, make(v0, c0));
        self.push_vertex(kind, clip, make(v1, c1));
        self.push_vertex(kind, clip, make(v2, c2));
    }

    #[allow(clippy::too_many_arguments)]
    fn push_tex_tri_shaded_psx(
        &mut self,
        v0: (i32, i32),
        uv0: (u16, u16),
        c0: [u8; 4],
        v1: (i32, i32),
        uv1: (u16, u16),
        c1: [u8; 4],
        v2: (i32, i32),
        uv2: (u16, u16),
        c2: [u8; 4],
        prim_flags: u32,
        kind: BlendKind,
    ) {
        // Match the CPU rasterizer and PS1 per-triangle extent rejection.
        // Quad halves are checked independently. Textured rectangles reach
        // this helper only after splitting into at most 256-pixel UV spans.
        if triangle_exceeds_hw_extent(v0, v1, v2) {
            return;
        }
        if kind == BlendKind::Opaque {
            self.push_tex_tri_shaded(v0, uv0, c0, v1, uv1, c1, v2, uv2, c2, prim_flags, kind);
            return;
        }

        self.push_tex_tri_shaded(
            v0,
            uv0,
            c0,
            v1,
            uv1,
            c1,
            v2,
            uv2,
            c2,
            prim_flags | fbits::TEX_OPAQUE_PASS,
            BlendKind::Opaque,
        );
        self.push_tex_tri_shaded(
            v0,
            uv0,
            c0,
            v1,
            uv1,
            c1,
            v2,
            uv2,
            c2,
            prim_flags | fbits::TEX_SEMI_PASS,
            kind,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn push_tex_tri_shaded(
        &mut self,
        v0: (i32, i32),
        uv0: (u16, u16),
        c0: [u8; 4],
        v1: (i32, i32),
        uv1: (u16, u16),
        c1: [u8; 4],
        v2: (i32, i32),
        uv2: (u16, u16),
        c2: [u8; 4],
        prim_flags: u32,
        kind: BlendKind,
    ) {
        let clip = self.current_clip();
        let tex_window = self.tex_window_word();
        let rgb = |c: [u8; 4]| (i32::from(c[0]), i32::from(c[1]), i32::from(c[2]));
        let uv_i = |uv: (u16, u16)| (i32::from(uv.0), i32::from(uv.1));
        let Some(planes) = attribute_planes(
            [v0, v1, v2],
            [rgb(c0), rgb(c1), rgb(c2)],
            [uv_i(uv0), uv_i(uv1), uv_i(uv2)],
        ) else {
            return;
        };
        let prim_flags = prim_flags | fbits::PLANE_RGB | fbits::PLANE_UV;
        let make = |v: (i32, i32), uv: (u16, u16), c: [u8; 4]| HwVertex {
            pos: [v.0 as i16, v.1 as i16],
            color: c,
            uv: [uv.0, uv.1],
            flags: prim_flags,
            tex_window,
            planes,
        };
        self.push_vertex(kind, clip, make(v0, uv0, c0));
        self.push_vertex(kind, clip, make(v1, uv1, c1));
        self.push_vertex(kind, clip, make(v2, uv2, c2));
    }

    // ----- Phase 3: rectangles -----

    /// `0x02` -- fill rectangle. Clears a VRAM region to a solid
    /// colour. Bypasses `draw_offset` (XY is absolute VRAM coords)
    /// and `draw_area` (always opaque, ignores scissor). Most demos
    /// emit one per frame as their clear-screen primitive -- without
    /// this the HW target keeps stale pixels everywhere the game
    /// hasn't redrawn this frame.
    ///
    /// Packet: `[cmd+rgb24, xy, wh]`
    /// - xy: 10-bit x in low 16, 9-bit y in high 16 (no sign extend)
    /// - wh: 10-bit w in low 16, 9-bit h in high 16
    /// - color: low 24 bits of cmd word
    fn emit_fill_rect(&mut self, cmd: u32, x: u32, y: u32, w: u32, h: u32) {
        let (x, y, w, h) = (x as i32, y as i32, w as i32, h as i32);
        if w <= 0 || h <= 0 {
            return;
        }
        let color = mono_color_rgba8(cmd);
        // Always opaque, regardless of state -- fills aren't blended.
        let clip = full_clip();
        let make = |vx: i32, vy: i32| HwVertex {
            pos: [vx as i16, vy as i16],
            color,
            uv: [0, 0],
            flags: 0,
            tex_window: 0,
            planes: [[0; 4]; 4],
        };
        // Two tris covering [x..x+w] × [y..y+h]. Same winding as
        // push_mono_rect -- semi-trans / mask-bit behaviour stays
        // pixel-equivalent in later phases.
        let v00 = (x, y);
        let v10 = (x + w, y);
        let v01 = (x, y + h);
        let v11 = (x + w, y + h);
        for v in [v00, v10, v01] {
            self.push_vertex(BlendKind::Opaque, clip, make(v.0, v.1));
        }
        for v in [v10, v11, v01] {
            self.push_vertex(BlendKind::Opaque, clip, make(v.0, v.1));
        }
    }

    fn push_mono_rect(&mut self, cmd: u32, x: i32, y: i32, w: i32, h: i32) {
        if w <= 0 || h <= 0 {
            return;
        }
        let color = mono_color_rgba8(cmd);
        let kind = self.blend_kind(cmd);
        let v00 = (x, y);
        let v10 = (x + w, y);
        let v01 = (x, y + h);
        let v11 = (x + w, y + h);
        self.push_tri(v00, v10, v01, color, kind);
        self.push_tri(v10, v11, v01, color, kind);
    }

    fn push_tex_rect(
        &mut self,
        cmd: u32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        uv0: (u8, u8),
        clut: (u32, u32),
    ) {
        if w <= 0 || h <= 0 {
            return;
        }
        let color = tex_tint(cmd);
        let prim_flags = self.tex_prim_flags(cmd, clut, true);
        let kind = self.blend_kind(cmd);
        // Sprite UV counters are 8-bit on PS1 and wrap per pixel.
        // Host-GPU interpolation cannot represent a 255→0 jump
        // inside one quad, so split at U/V wrap boundaries. E1's
        // rectangle flip bits reverse the counter direction.
        let u0 = uv0.0 as i32;
        let v0 = uv0.1 as i32;
        let flip_x = self.interp.state.flip_x;
        let flip_y = self.interp.state.flip_y;
        let mut dy = 0;
        while dy < h {
            let src_y = if flip_y { v0 - dy } else { v0 + dy };
            let y_phase = src_y & 0xff;
            let chunk_h = (h - dy).min(if flip_y { y_phase + 1 } else { 256 - y_phase });
            let (uv_top_v, uv_bottom_v) = if flip_y {
                ((y_phase + 1) as u16, (y_phase + 1 - chunk_h) as u16)
            } else {
                (y_phase as u16, (y_phase + chunk_h) as u16)
            };

            let mut dx = 0;
            while dx < w {
                let src_x = if flip_x { u0 + 1 - dx } else { u0 + dx };
                let x_phase = src_x & 0xff;
                let chunk_w = (w - dx).min(if flip_x { x_phase + 1 } else { 256 - x_phase });
                let (uv_left_u, uv_right_u) = if flip_x {
                    ((x_phase + 1) as u16, (x_phase + 1 - chunk_w) as u16)
                } else {
                    (x_phase as u16, (x_phase + chunk_w) as u16)
                };

                let p_a = (x + dx, y + dy);
                let p_b = (x + dx + chunk_w, y + dy);
                let p_c = (x + dx, y + dy + chunk_h);
                let p_d = (x + dx + chunk_w, y + dy + chunk_h);
                let uv_a = (uv_left_u, uv_top_v);
                let uv_b = (uv_right_u, uv_top_v);
                let uv_c = (uv_left_u, uv_bottom_v);
                let uv_d = (uv_right_u, uv_bottom_v);
                self.push_tex_tri_psx(p_a, uv_a, p_b, uv_b, p_c, uv_c, color, prim_flags, kind);
                self.push_tex_tri_psx(p_b, uv_b, p_d, uv_d, p_c, uv_c, color, prim_flags, kind);
                dx += chunk_w;
            }
            dy += chunk_h;
        }
    }
}

/// The CPU rasterizer's attribute planes for one triangle, in the order the
/// CPU hands it the vertices (`emulator_core::gpu::tri_raster_setup`), packed
/// the way `HwVertex::planes` carries them. `None` when the CPU draws
/// nothing: an attribute triangle with a zero determinant or no height.
fn attribute_planes(
    v: [(i32, i32); 3],
    rgb: [(i32, i32, i32); 3],
    uv: [(i32, i32); 3],
) -> Option<[[u32; 4]; 4]> {
    let setup = emulator_core::gpu::tri_raster_setup(v, rgb, uv, true)?;
    let mut words = [0u32; 16];
    for (channel, (dadx, dady, base)) in setup.planes.into_iter().enumerate() {
        words[channel * 3] = dadx;
        words[channel * 3 + 1] = dady;
        words[channel * 3 + 2] = base;
    }
    let mut planes = [[0u32; 4]; 4];
    for (i, word) in words.into_iter().enumerate() {
        planes[i / 4][i % 4] = word;
    }
    Some(planes)
}

/// Pack a sprite walk only when both triangle planes agree. Packed for `AXIS_UV` as
/// `[left, top, width, left_u0, left_v0, right_u0, right_v0, d_left_u,
/// d_left_v, d_right_u, d_right_v]`, all as i32 words. `None` when the quad
/// does not take that path (or has no area, where the CPU draws nothing).
fn axis_quad_words(v: [(i32, i32); 4], uv: [(i32, i32); 4]) -> Option<[[u32; 4]; 4]> {
    let [v0, v1, v2, v3] = v;
    let [t0, t1, t2, t3] = uv;
    if v0.1 != v1.1 || v2.1 != v3.1 || v0.0 != v2.0 || v1.0 != v3.0 {
        return None;
    }
    let (x0, x1, y0, y1) = (v0.0, v1.0, v0.1, v2.1);
    let (left, right) = (x0.min(x1), x0.max(x1));
    let (top, bottom) = (y0.min(y1), y0.max(y1));
    let (width, height) = (right - left, bottom - top);
    if width <= 0 || !crate::primitive::shared_uv_plane(height, uv) {
        return None;
    }
    let (top_a, bottom_a, top_b, bottom_b) = if y0 <= y1 {
        (t0, t2, t1, t3)
    } else {
        (t2, t0, t3, t1)
    };
    let (left_top, left_bottom, right_top, right_bottom) = if x0 <= x1 {
        (top_a, bottom_a, top_b, bottom_b)
    } else {
        (top_b, bottom_b, top_a, bottom_a)
    };
    const SHIFT: i64 = 12;
    const HALF: i64 = 1 << (SHIFT - 1);
    let start = |t: i32| ((i64::from(t)) << SHIFT) + HALF;
    let step =
        |a: i32, b: i32| (((i64::from(b) - i64::from(a)) << SHIFT) / i64::from(height)) as i32;
    let words: [i32; 11] = [
        left,
        top,
        width,
        start(left_top.0) as i32,
        start(left_top.1) as i32,
        start(right_top.0) as i32,
        start(right_top.1) as i32,
        step(left_top.0, left_bottom.0),
        step(left_top.1, left_bottom.1),
        step(right_top.0, right_bottom.0),
        step(right_top.1, right_bottom.1),
    ];
    let mut planes = [[0u32; 4]; 4];
    for (i, w) in words.into_iter().enumerate() {
        planes[i / 4][i % 4] = w as u32;
    }
    Some(planes)
}

/// Whether four quad vertices are the corners of an axis-aligned rectangle of
/// non-zero area, in any order.
fn is_axis_rect(v: [(i32, i32); 4]) -> bool {
    let x0 = v.iter().map(|p| p.0).min().unwrap_or(0);
    let x1 = v.iter().map(|p| p.0).max().unwrap_or(0);
    let y0 = v.iter().map(|p| p.1).min().unwrap_or(0);
    let y1 = v.iter().map(|p| p.1).max().unwrap_or(0);
    if x0 == x1 || y0 == y1 {
        return false;
    }
    [(x0, y0), (x1, y0), (x0, y1), (x1, y1)]
        .iter()
        .all(|corner| v.contains(corner))
}

// Same limits as emulator-core::gpu::raster. Apply after signed vertex
// decoding and before host clipping; a giant polygon is rejected by PS1,
// not clipped into a visible polygon by the host GPU.
fn triangle_exceeds_hw_extent(a: (i32, i32), b: (i32, i32), c: (i32, i32)) -> bool {
    [(a, b), (b, c), (c, a)]
        .iter()
        .any(|(a, b)| (a.0 - b.0).abs() > 1023 || (a.1 - b.1).abs() > 511)
}

/// Whether a triangle the host would clip has a pixel corner exactly on one of
/// its clipped edges, inside the draw area. The host rebuilds an edge with a
/// vertex outside VRAM in f32, so only such a tie can land on the wrong side
/// (any other pixel is at least 1 / 1500 of a pixel from every edge, far above
/// the rounding); an edge with both vertices inside is exact. The corner is a
/// lattice point on the edge strictly between its two vertices, which exists
/// only when the edge's step reduced by the gcd is smaller than the edge.
pub(crate) fn clipped_edge_has_tie(v: [(i32, i32); 3], clip: [u16; 4]) -> bool {
    let outside = |(x, y): (i32, i32)| {
        x < 0
            || y < 0
            || x >= crate::target::VRAM_WIDTH as i32
            || y >= crate::target::VRAM_HEIGHT as i32
    };
    let [left, top, right, bottom] = clip.map(i32::from);
    (0..3).any(|i| {
        let (a, b) = (v[i], v[(i + 1) % 3]);
        if !outside(a) && !outside(b) {
            return false;
        }
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let g = gcd(dx.unsigned_abs(), dy.unsigned_abs()) as i32;
        (1..g).any(|k| {
            let (x, y) = (a.0 + k * (dx / g), a.1 + k * (dy / g));
            (left..=right).contains(&x) && (top..=bottom).contains(&y)
        })
    })
}

/// Evaluate a clipped row at the rectangle boundary, half a sample left of x.
/// For one-sample spans use the sole covered colour at both ends. Otherwise
/// each endpoint is at most half a colour step beyond a covered sample, so
/// [-127.5, 382.5] fits in signed Q6. Use the original colours and positions
/// since an 8.24 plane cannot represent an arbitrarily steep gradient.
fn span_rgb_q6(p: [(i32, i32); 3], tri: &[HwVertex; 3], x: i32, y: i32, single: bool) -> [i16; 3] {
    let edge = |a: usize, b: usize| {
        let (ax, ay) = p[a];
        let (bx, by) = p[b];
        i64::from(bx - ax) * i64::from(2 * (y - ay))
            - i64::from(by - ay) * i64::from(2 * (x - ax) - i32::from(!single))
    };
    let w = [edge(1, 2), edge(2, 0), edge(0, 1)];
    let area = w[0] + w[1] + w[2];
    std::array::from_fn(|c| {
        let sum: i64 = (0..3).map(|i| w[i] * i64::from(tri[i].color[c])).sum();
        ((sum * 64 + area / 2) / area) as i16
    })
}

/// `HwVertex::planes[3][3]` for a vertex placed at host pixel `(x, y)` of the
/// scaled target (see `pipeline::HOST_POSITION`).
fn host_position_word(x: i32, y: i32) -> u32 {
    crate::pipeline::HOST_POSITION | ((y as u32 & 0x7fff) << 16) | (x as u32 & 0x7fff)
}

/// The host samples a polygon triangle covers on a target `scale` times the
/// PSX resolution, as rows `(y, x0, x1)`: host row `y`, host columns
/// `x0..x1`, clipped to the draw area `clip`. `None` for a triangle with no
/// area, which the caller draws as whole-pixel spans like the CPU.
///
/// A polygon is drawn shifted (see `vs_main` in `prim.wgsl`) and the host
/// samples pixel centres, which is the same as sampling integer points
/// against the triangle with vertices `scale * v + o`, `o` being 1 at scale
/// 3 (half a PSX pixel, 1.5 host pixels, less the centre's 0.5) and 0 at the
/// other scales (half a host pixel less the centre's 0.5). A sample on an
/// edge goes by the top-left rule, the host rasterizer's own, so a triangle
/// drawn here and its neighbour drawn by the host split the samples of a
/// shared edge between them exactly: neither leaves one uncovered and
/// neither covers one twice. All of it is integer arithmetic, so no clipper
/// rounding can move a tie (the reason these triangles are not handed to the
/// host).
pub(crate) fn host_sample_spans(
    v: [(i32, i32); 3],
    scale: u32,
    clip: [u16; 4],
) -> Option<Vec<(i32, i32, i32)>> {
    let s = i64::from(scale);
    let o = i64::from(scale == 3);
    let mut p = v.map(|(x, y)| (s * i64::from(x) + o, s * i64::from(y) + o));
    let area = (p[1].0 - p[0].0) * (p[2].1 - p[0].1) - (p[1].1 - p[0].1) * (p[2].0 - p[0].0);
    if area == 0 {
        return None;
    }
    if area < 0 {
        // Wind every triangle the same way: inside is where every edge
        // function below is positive (y grows downwards).
        p.swap(1, 2);
    }
    let [left, top, right, bottom] = clip.map(i64::from);
    let (x_lo, x_hi) = (left * s, (right + 1) * s - 1);
    let y_lo = (top * s).max(p.iter().map(|q| q.1).min()?);
    let y_hi = ((bottom + 1) * s - 1).min(p.iter().map(|q| q.1).max()?);
    let mut rows = Vec::new();
    for y in y_lo..=y_hi {
        let (mut lo, mut hi) = (x_lo, x_hi);
        for i in 0..3 {
            let (a, b) = (p[i], p[(i + 1) % 3]);
            let (dx, dy) = (b.0 - a.0, b.1 - a.1);
            // A top edge (horizontal, inside below) or a left edge (inside
            // to its right) owns the samples exactly on it.
            let owns_ties = dy < 0 || (dy == 0 && dx > 0);
            let need = i64::from(!owns_ties);
            // Edge function at (x, y): dx * (y - a.y) - dy * (x - a.x),
            // linear in x as k * x + c, and the sample needs it >= need.
            let k = -dy;
            let c = dx * (y - a.1) + dy * a.0;
            match k.cmp(&0) {
                std::cmp::Ordering::Greater => {
                    lo = lo.max((need - c).div_euclid(k) + i64::from((need - c).rem_euclid(k) != 0))
                }
                std::cmp::Ordering::Less => hi = hi.min((c - need).div_euclid(-k)),
                std::cmp::Ordering::Equal if c < need => hi = lo - 1,
                std::cmp::Ordering::Equal => {}
            }
        }
        if lo <= hi {
            rows.push((y as i32, lo as i32, hi as i32 + 1));
        }
    }
    Some(rows)
}

fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

fn full_clip() -> [u16; 4] {
    [
        0,
        0,
        (crate::target::VRAM_WIDTH - 1) as u16,
        (crate::target::VRAM_HEIGHT - 1) as u16,
    ]
}

impl Default for Translator {
    fn default() -> Self {
        Self::new()
    }
}

/// Whether the CPU's two triangles of a quad, `(v1, v3, v2)` and `(v0, v1, v2)`,
/// have the same colour and texture planes.
///
/// It decides who owns the pixels on the shared diagonal: the second
/// triangle, by the CPU's corner sampling. The host samples pixel centres, so
/// on an unshifted (sprite-shaped) quad the ownership band along the diagonal
/// is not the CPU's and the centre sample would take the wrong triangle's
/// attributes wherever the planes differ, as they do for four unrelated
/// corner colours. Such a quad keeps the half-pixel shift that gives the
/// CPU's ownership at the centre sample, and so is not nearest-neighbour at
/// its borders; a quad whose planes agree cannot show the difference.
fn quad_attributes_coplanar(
    v: [(i32, i32); 4],
    rgb: Option<[(i32, i32, i32); 4]>,
    uv: Option<[(i32, i32); 4]>,
) -> bool {
    let planes = |i: [usize; 3]| {
        attribute_planes(
            i.map(|k| v[k]),
            i.map(|k| rgb.map_or((0, 0, 0), |c| c[k])),
            i.map(|k| uv.map_or((0, 0), |t| t[k])),
        )
    };
    match (planes([1, 3, 2]), planes([0, 1, 2])) {
        (Some(second), Some(first)) => first == second,
        _ => false,
    }
}

fn rgb_of_word(c: u32) -> (i32, i32, i32) {
    (
        (c & 0xff) as i32,
        ((c >> 8) & 0xff) as i32,
        ((c >> 16) & 0xff) as i32,
    )
}

/// A straight run of same-coloured pixels of one line, as inclusive bounds.
struct LineRect {
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    rgb: [u8; 3],
}

impl LineRect {
    fn new(x: i32, y: i32, rgb: [u8; 3]) -> Self {
        Self {
            x0: x,
            y0: y,
            x1: x,
            y1: y,
            rgb,
        }
    }

    /// Grow by the pixel `(x, y)` if it continues this run in a straight line
    /// with the same colour. Returns whether it did.
    fn extend(&mut self, x: i32, y: i32, rgb: [u8; 3]) -> bool {
        if rgb != self.rgb {
            return false;
        }
        if self.y0 == self.y1 && y == self.y0 && x == self.x1 + 1 {
            self.x1 = x;
            true
        } else if self.x0 == self.x1 && x == self.x0 && y == self.y1 + 1 {
            self.y1 = y;
            true
        } else if self.x0 == self.x1 && x == self.x0 && y == self.y0 - 1 {
            self.y0 = y;
            true
        } else {
            false
        }
    }
}

/// Convert a GP0 cmd word's low 24 bits into an RGBA8 tuple. PSX
/// writes BGR15 to VRAM; the CPU rasterizer goes via
/// `rgb24_to_bgr15` then `plot_pixel`, which is what shows up on
/// screen. For the HW renderer we keep RGB8 because the output
/// texture is `Rgba8UnormSrgb` -- the channel reduction to 5 bits
/// happens on the CPU side, the HW side renders the full-precision
/// RGB. Phase 7 may add a knob to clamp to PSX 5-bit precision for
/// strict-look games.
fn mono_color_rgba8(cmd: u32) -> [u8; 4] {
    let (r, g, b) = decode_tint(cmd & 0x00ff_ffff);
    let _ = rgb24_to_bgr15; // imported for future BGR15 round-trip
    [r, g, b, 0xff]
}

/// Tint colour for a textured primitive. Same layout as the mono
/// case (low 24 bits of `cmd`). Used as the modulator on top of
/// the sampled texel; raw-texture mode skips this and uses
/// `(0x80, 0x80, 0x80)` semantics, but we leave the original
/// tint here and let the shader decide whether to modulate
/// based on the `RAW_TEXTURE` flag bit. Keeps the vertex format
/// uniform across raw / non-raw primitives.
fn tex_tint(cmd: u32) -> [u8; 4] {
    let (r, g, b) = decode_tint(cmd & 0x00ff_ffff);
    [r, g, b, 0xff]
}

fn uv16(uv: (u8, u8)) -> (u16, u16) {
    (uv.0 as u16, uv.1 as u16)
}

#[cfg(test)]
mod tests {
    use super::*;
    use emulator_core::gpu::GpuCmdLogEntry;

    #[test]
    fn clipped_edge_ties_need_an_outside_vertex_and_a_lattice_point() {
        let area = [0, 0, 1023, 511];
        // A title-screen floor ribbon: (106, 211) to (-270, 395) steps (-47, 23),
        // so (59, 234) is a corner exactly on the edge.
        let ribbon = [(-270, 395), (-392, 369), (106, 211)];
        assert!(clipped_edge_has_tie(ribbon, area));
        // The same triangle moved inside VRAM is not clipped.
        assert!(!clipped_edge_has_tie(
            ribbon.map(|(x, y)| (x + 400, y - 150)),
            area
        ));
        // Edges whose reduced step is the whole edge have no corner between
        // their vertices.
        assert!(!clipped_edge_has_tie([(-5, 0), (100, 53), (51, 201)], area));
        // A tie outside the draw area does not matter.
        assert!(!clipped_edge_has_tie(ribbon, [200, 0, 1023, 511]));
        // A clipped triangle whose only ties are on edges with both vertices
        // inside VRAM keeps the host path: (-51,10) is outside, the edge
        // (0,0)-(90,60) has the corner (45,30) but both its vertices are inside.
        assert!(!clipped_edge_has_tie([(0, 0), (90, 60), (-51, 10)], area));
    }

    fn entry(opcode: u8, fifo: Vec<u32>) -> GpuCmdLogEntry {
        GpuCmdLogEntry {
            index: 0,
            opcode,
            fifo: fifo.into(),
        }
    }

    #[test]
    fn textured_polygon_extent_boundaries_and_quad_halves() {
        assert!(!triangle_exceeds_hw_extent((0, 0), (1023, 0), (0, 511)));
        assert!(triangle_exceeds_hw_extent((0, 0), (1024, 0), (0, 511)));
        assert!(triangle_exceeds_hw_extent((0, 0), (1023, 0), (0, 512)));
        assert!(triangle_exceeds_hw_extent((-1, 0), (1023, 0), (0, 1)));
        // Only the second half (v0,v1,v2) fits. Rejecting the complete quad
        // would incorrectly lose these three valid vertices.
        let log = [entry(
            0x2c,
            vec![
                0x2c80_8080,
                xy(0, 0),
                0,
                xy(32, 0),
                0,
                xy(0, 32),
                0,
                xy(32, 600),
                0,
            ],
        )];
        let mut translator = Translator::new();
        let frame = translator.translate(&log);
        assert_eq!(frame.total(), 3);
        assert_eq!(frame.vertices[0].pos, [0, 0]);
        assert_eq!(frame.vertices[1].pos, [32, 0]);
        assert_eq!(frame.vertices[2].pos, [0, 32]);
    }

    #[test]
    fn flat_and_gouraud_textured_polygons_reject_oversized_halves() {
        for opcode in (0x24u8..=0x3f).filter(|opcode| opcode & 4 != 0) {
            let vertices = [(0, 0), (32, 0), (0, 512), (32, 600)];
            let count = if opcode & 8 != 0 { 4 } else { 3 };
            let mut words = vec![(u32::from(opcode) << 24) | 0x808080];
            for (i, &(x, y)) in vertices[..count].iter().enumerate() {
                if i > 0 && opcode & 0x10 != 0 {
                    words.push(0x808080);
                }
                words.extend_from_slice(&[xy(x, y), 0]);
            }
            let mut translator = Translator::new();
            let log = [entry(opcode, words)];
            assert_eq!(translator.translate(&log).total(), 0, "opcode {opcode:x}");
        }
    }

    fn xy(x: u16, y: u16) -> u32 {
        u32::from(x) | (u32::from(y) << 16)
    }

    fn uv(u: u8, v: u8, high: u16) -> u32 {
        u32::from(u) | (u32::from(v) << 8) | (u32::from(high) << 16)
    }

    /// GP0(E1) with dither on, then one primitive. Returns the flag
    /// word every emitted vertex carries.
    fn dithered_prim_flags(opcode: u8, fifo: Vec<u32>) -> u32 {
        let log = [entry(0xe1, vec![0xe100_0200]), entry(opcode, fifo)];
        let mut translator = Translator::new();
        let frame = translator.translate(&log);
        assert!(frame.total() > 0, "primitive emitted nothing");
        let flags = frame.vertices[0].flags;
        for v in frame.vertices {
            assert_eq!(v.flags, flags, "flags must be uniform across the prim");
        }
        flags
    }

    /// Which primitives inherit GP0(E1) bit 9. The CPU rasterizer's
    /// rule is not "dither unless raw": for flat-tint textured prims it
    /// gates on `tint != RAW_TEXTURE_TINT`, and that sentinel is the
    /// identity tint 0x808080, so an unmodulated non-raw sprite skips
    /// dither too. Shaded-textured prims have per-vertex tints and no
    /// sentinel, so they gate on `!raw` alone. Getting this wrong
    /// dithers (or fails to dither) whole classes of sprite against the
    /// CPU backend.
    #[test]
    fn dither_flag_follows_the_cpu_per_primitive_rule() {
        let tri = |tint: u32| vec![tint, xy(10, 10), xy(20, 10), xy(10, 20)];
        let tex_tri = |cmd: u32| {
            vec![
                cmd,
                xy(10, 10),
                uv(0, 0, 0),
                xy(20, 10),
                uv(8, 0, 0),
                xy(10, 20),
                uv(0, 8, 0),
            ]
        };

        // Gouraud + mono: colour-only prims. The CPU dithers the
        // Gouraud walker and leaves flat mono on the undithered path.
        assert_ne!(
            dithered_prim_flags(
                0x30,
                vec![
                    0x3040_8040,
                    xy(10, 10),
                    0x00c0_40c0,
                    xy(20, 10),
                    0x0080_c080,
                    xy(10, 20)
                ]
            ) & fbits::DITHER,
            0,
            "Gouraud triangle must dither"
        );
        assert_eq!(
            dithered_prim_flags(0x20, tri(0x2040_8040)) & fbits::DITHER,
            0,
            "flat mono triangle must not dither"
        );

        // Flat-tint textured: dither unless raw or identity-tinted.
        assert_ne!(
            dithered_prim_flags(0x24, tex_tri(0x2440_8040)) & fbits::DITHER,
            0,
            "tint-modulated textured triangle must dither"
        );
        assert_eq!(
            dithered_prim_flags(0x24, tex_tri(0x2480_8080)) & fbits::DITHER,
            0,
            "identity tint hits the CPU's RAW_TEXTURE_TINT sentinel"
        );
        assert_eq!(
            dithered_prim_flags(0x25, tex_tri(0x2540_8040)) & fbits::DITHER,
            0,
            "raw-texture triangle must not dither"
        );

        // Shaded-textured: no sentinel, so the identity tint still
        // dithers; the raw bit still suppresses it.
        let shaded_tex = |cmd: u32| {
            vec![
                cmd,
                xy(10, 10),
                uv(0, 0, 0),
                0x0080_8080,
                xy(20, 10),
                uv(8, 0, 0),
                0x0080_8080,
                xy(10, 20),
                uv(0, 8, 0),
            ]
        };
        assert_ne!(
            dithered_prim_flags(0x34, shaded_tex(0x3480_8080)) & fbits::DITHER,
            0,
            "shaded-textured triangle dithers even at the identity tint"
        );
        assert_eq!(
            dithered_prim_flags(0x35, shaded_tex(0x3580_8080)) & fbits::DITHER,
            0,
            "raw shaded-textured triangle must not dither"
        );
    }

    /// Without GP0(E1) bit 9 nothing carries the flag -- guards against
    /// a fix that just turns dither on unconditionally.
    #[test]
    fn no_dither_flag_when_e1_bit_9_is_clear() {
        let log = [
            entry(0xe1, vec![0xe100_0000]),
            entry(
                0x30,
                vec![
                    0x3040_8040,
                    xy(10, 10),
                    0x00c0_40c0,
                    xy(20, 10),
                    0x0080_c080,
                    xy(10, 20),
                ],
            ),
        ];
        let mut translator = Translator::new();
        let frame = translator.translate(&log);
        assert!(frame.total() > 0);
        for v in frame.vertices {
            assert_eq!(v.flags & fbits::DITHER, 0);
        }
    }

    /// Polygons are tagged for the half-pixel shift that lines the host's
    /// centre sampling up with the CPU's corner sampling; rectangles, fills
    /// and lines are exact-pixel shapes and must stay untagged.
    #[test]
    fn only_polygon_vertices_are_corner_sampled() {
        let polygons = [
            entry(0x20, vec![0x2040_8040, xy(10, 10), xy(20, 10), xy(10, 20)]),
            entry(
                0x24,
                vec![
                    0x2480_8080,
                    xy(10, 10),
                    uv(0, 0, 0),
                    xy(20, 10),
                    uv(8, 0, 0),
                    xy(10, 20),
                    uv(0, 8, 0),
                ],
            ),
            entry(
                0x30,
                vec![
                    0x3000_00ff,
                    xy(10, 10),
                    0x0000_ff00,
                    xy(20, 10),
                    0x00ff_0000,
                    xy(10, 20),
                ],
            ),
        ];
        for log in polygons {
            let mut translator = Translator::new();
            let frame = translator.translate(std::slice::from_ref(&log));
            assert!(frame.total() >= 3);
            for v in frame.vertices {
                assert_ne!(
                    v.flags & fbits::CORNER_SAMPLED,
                    0,
                    "opcode {:#x}",
                    log.opcode
                );
            }
        }
        let exact = [
            entry(0x60, vec![0x6000_00ff, xy(10, 10), 0x0004_0004]),
            entry(0x65, vec![0x6580_8080, xy(10, 20), uv(0, 0, 0), xy(4, 4)]),
            entry(0x02, vec![0x0200_00ff, xy(0, 0), 0x0004_0004]),
            entry(0x40, vec![0x4000_00ff, xy(10, 10), xy(30, 40)]),
        ];
        for log in exact {
            let mut translator = Translator::new();
            let frame = translator.translate(std::slice::from_ref(&log));
            assert!(
                frame.total() > 0,
                "opcode {:#x} emitted nothing",
                log.opcode
            );
            for v in frame.vertices {
                assert_eq!(
                    v.flags & fbits::CORNER_SAMPLED,
                    0,
                    "opcode {:#x}",
                    log.opcode
                );
            }
        }
    }

    #[test]
    fn opaque_textured_tri_emits_one_opaque_pass() {
        let log = [entry(
            0x24,
            vec![
                0x2480_8080,
                xy(10, 10),
                uv(0, 0, 0),
                xy(20, 10),
                uv(8, 0, 0),
                xy(10, 20),
                uv(0, 8, 0),
            ],
        )];
        let mut translator = Translator::new();
        let frame = translator.translate(&log);

        assert_eq!(frame.total(), 3);
        assert_eq!(frame.runs.len(), 1);
        assert_eq!(frame.runs[0].kind, BlendKind::Opaque);
        assert_eq!(frame.runs[0].count, 3);
        for v in frame.vertices {
            assert_eq!(v.flags & fbits::TEX_OPAQUE_PASS, 0);
            assert_eq!(v.flags & fbits::TEX_SEMI_PASS, 0);
        }
    }

    #[test]
    fn textured_quad_uses_cpu_split_order() {
        let log = [entry(
            0x2c,
            vec![
                0x2c80_8080,
                xy(10, 10),
                uv(1, 2, 0),
                xy(20, 10),
                uv(11, 2, 0),
                xy(10, 20),
                uv(1, 12, 0),
                xy(20, 20),
                uv(11, 12, 0),
            ],
        )];
        let mut translator = Translator::new();
        let frame = translator.translate(&log);

        assert_eq!(frame.total(), 6);
        let actual: Vec<([i16; 2], [u16; 2])> =
            frame.vertices.iter().map(|v| (v.pos, v.uv)).collect();
        assert_eq!(
            actual,
            vec![
                ([20, 10], [11, 2]),
                ([20, 20], [11, 12]),
                ([10, 20], [1, 12]),
                ([10, 10], [1, 2]),
                ([20, 10], [11, 2]),
                ([10, 20], [1, 12]),
            ]
        );
    }

    #[test]
    fn textured_tri_carries_active_texture_window_to_vertices() {
        let log = [
            entry(0xe2, vec![0xe204_2318]),
            entry(
                0x24,
                vec![
                    0x2480_8080,
                    xy(10, 10),
                    uv(0, 0, 0),
                    xy(20, 10),
                    uv(64, 0, 0),
                    xy(10, 20),
                    uv(0, 128, 0),
                ],
            ),
        ];
        let mut translator = Translator::new();
        let frame = translator.translate(&log);

        assert_eq!(frame.total(), 3);
        for v in frame.vertices {
            assert_eq!(v.tex_window, 0x4040_c0c0);
        }
    }

    #[test]
    fn textured_rect_splits_at_u_wrap_boundary() {
        let log = [entry(
            0x65,
            vec![0x6580_8080, xy(10, 20), uv(250, 0, 0), xy(20, 1)],
        )];
        let mut translator = Translator::new();
        let frame = translator.translate(&log);

        assert_eq!(frame.total(), 12);
        let actual: Vec<([i16; 2], [u16; 2])> =
            frame.vertices.iter().map(|v| (v.pos, v.uv)).collect();
        assert_eq!(
            &actual[0..6],
            &[
                ([10, 20], [250, 0]),
                ([16, 20], [256, 0]),
                ([10, 21], [250, 1]),
                ([16, 20], [256, 0]),
                ([16, 21], [256, 1]),
                ([10, 21], [250, 1]),
            ]
        );
        assert_eq!(
            &actual[6..12],
            &[
                ([16, 20], [0, 0]),
                ([30, 20], [14, 0]),
                ([16, 21], [0, 1]),
                ([30, 20], [14, 0]),
                ([30, 21], [14, 1]),
                ([16, 21], [0, 1]),
            ]
        );
    }

    #[test]
    fn textured_rect_honors_draw_mode_x_flip() {
        let log = [
            entry(0xe1, vec![0xe100_1000]),
            entry(0x65, vec![0x6580_8080, xy(10, 20), uv(0, 0, 0), xy(20, 1)]),
        ];
        let mut translator = Translator::new();
        let frame = translator.translate(&log);

        // Silicon starts at u0+1 then counts down. Starting at zero
        // therefore wraps after two pixels and needs two host quads.
        assert_eq!(frame.total(), 12);
        let actual: Vec<([i16; 2], [u16; 2])> =
            frame.vertices.iter().map(|v| (v.pos, v.uv)).collect();
        assert_eq!(
            actual,
            vec![
                ([10, 20], [2, 0]),
                ([12, 20], [0, 0]),
                ([10, 21], [2, 1]),
                ([12, 20], [0, 0]),
                ([12, 21], [0, 1]),
                ([10, 21], [2, 1]),
                ([12, 20], [256, 0]),
                ([30, 20], [238, 0]),
                ([12, 21], [256, 1]),
                ([30, 20], [238, 0]),
                ([30, 21], [238, 1]),
                ([12, 21], [256, 1]),
            ]
        );
    }

    #[test]
    fn draw_mode_preserves_active_texture_window() {
        let log = [
            entry(0xe2, vec![0xe204_2318]),
            entry(0xe1, vec![0xe100_0020]),
            entry(
                0x24,
                vec![
                    0x2480_8080,
                    xy(10, 10),
                    uv(0, 0, 0),
                    xy(20, 10),
                    uv(64, 0, 0),
                    xy(10, 20),
                    uv(0, 128, 0),
                ],
            ),
        ];
        let mut translator = Translator::new();
        let frame = translator.translate(&log);

        assert_eq!(frame.total(), 3);
        for v in frame.vertices {
            assert_eq!(v.tex_window, 0x4040_c0c0);
        }
    }

    #[test]
    fn semi_trans_textured_tri_splits_opaque_and_stp_passes() {
        let log = [entry(
            0x26,
            vec![
                0x2680_8080,
                xy(10, 10),
                uv(0, 0, 0),
                xy(20, 10),
                uv(8, 0, 0),
                xy(10, 20),
                uv(0, 8, 0),
            ],
        )];
        let mut translator = Translator::new();
        let frame = translator.translate(&log);

        assert_eq!(frame.total(), 6);
        assert_eq!(frame.runs.len(), 2);
        assert_eq!(frame.runs[0].kind, BlendKind::Opaque);
        assert_eq!(frame.runs[0].start, 0);
        assert_eq!(frame.runs[0].count, 3);
        assert_eq!(frame.runs[1].kind, BlendKind::Average);
        assert_eq!(frame.runs[1].start, 3);
        assert_eq!(frame.runs[1].count, 3);

        for v in &frame.vertices[0..3] {
            assert_ne!(v.flags & fbits::TEX_OPAQUE_PASS, 0);
            assert_eq!(v.flags & fbits::TEX_SEMI_PASS, 0);
        }
        for v in &frame.vertices[3..6] {
            assert_eq!(v.flags & fbits::TEX_OPAQUE_PASS, 0);
            assert_ne!(v.flags & fbits::TEX_SEMI_PASS, 0);
        }
    }

    #[test]
    fn wireframe_mono_tri_emits_edge_strips() {
        let log = [entry(
            0x20,
            vec![0x20ff_ffff, xy(10, 10), xy(20, 10), xy(10, 20)],
        )];
        let mut translator = Translator::new();
        let frame = translator.translate_with_wireframe(&log, true);

        // 3 edge strips x 6 verts; interiors are transparent (stale-edge
        // cleanup is the CPU-side journal, not a fill).
        assert_eq!(frame.total(), 18);
        assert_eq!(frame.runs.len(), 1);
        assert_eq!(frame.runs[0].kind, BlendKind::Opaque);
        assert_eq!(frame.runs[0].count, 18);
        for v in frame.vertices {
            assert_eq!(v.flags, 0);
        }
    }

    #[test]
    fn wireframe_textured_tri_ignores_texture_and_stays_opaque() {
        let log = [entry(
            0x26,
            vec![
                0x2680_8080,
                xy(10, 10),
                uv(0, 0, 0),
                xy(20, 10),
                uv(8, 0, 0),
                xy(10, 20),
                uv(0, 8, 0),
            ],
        )];
        let mut translator = Translator::new();
        let frame = translator.translate_with_wireframe(&log, true);

        // 3 edge strips x 6 verts; texture dropped, edges opaque.
        assert_eq!(frame.total(), 18);
        assert_eq!(frame.runs.len(), 1);
        assert_eq!(frame.runs[0].kind, BlendKind::Opaque);
        assert_eq!(frame.runs[0].count, 18);
        for v in frame.vertices {
            assert_eq!(v.flags, 0);
        }
    }

    #[test]
    fn wireframe_leaves_rectangles_filled() {
        let log = [entry(0x60, vec![0x60ff_ffff, xy(10, 10), xy(16, 16)])];
        let mut translator = Translator::new();
        let frame = translator.translate_with_wireframe(&log, true);

        assert_eq!(frame.total(), 6);
        assert_eq!(frame.runs.len(), 1);
        assert_eq!(frame.runs[0].kind, BlendKind::Opaque);
        assert_eq!(frame.runs[0].count, 6);
    }

    fn quad_positions(vertices: &[HwVertex]) -> Vec<[i16; 2]> {
        vertices.iter().map(|v| v.pos).collect()
    }

    #[test]
    fn horizontal_mono_line_is_one_rectangle() {
        // Horizontal line (10,20)->(30,20) plots x 10..=30 inclusive: one run.
        let log = [entry(0x40, vec![0x40ff_ffff, xy(10, 20), xy(30, 20)])];
        let mut translator = Translator::new();
        let frame = translator.translate(&log);

        assert_eq!(frame.total(), 6);
        assert_eq!(frame.runs.len(), 1);
        assert_eq!(frame.runs[0].kind, BlendKind::Opaque);
        assert_eq!(
            quad_positions(frame.vertices),
            vec![[10, 20], [31, 20], [10, 21], [31, 20], [31, 21], [10, 21]]
        );
        for v in frame.vertices {
            assert_eq!(v.color, [0xff, 0xff, 0xff, 0xff]);
            assert_eq!(v.flags, 0);
        }
    }

    #[test]
    fn reversed_mono_line_plots_the_same_pixels() {
        let forward = [entry(0x40, vec![0x40ff_ffff, xy(10, 20), xy(30, 20)])];
        let reversed = [entry(0x40, vec![0x40ff_ffff, xy(30, 20), xy(10, 20)])];
        let mut translator = Translator::new();
        let want = quad_positions(translator.translate(&forward).vertices);
        let got = quad_positions(translator.translate(&reversed).vertices);
        assert_eq!(got, want);
    }

    #[test]
    fn vertical_line_is_one_pixel_wide() {
        let log = [entry(0x40, vec![0x40ff_ffff, xy(5, 10), xy(5, 20)])];
        let mut translator = Translator::new();
        let frame = translator.translate(&log);

        assert_eq!(
            quad_positions(frame.vertices),
            vec![[5, 10], [6, 10], [5, 21], [6, 10], [6, 21], [5, 21]]
        );
    }

    #[test]
    fn shallow_line_follows_the_console_tie_break() {
        // The CPU plots (0,0) (1,1) (2,1) (3,2) (4,2) for (0,0)->(4,2): the
        // half-pixel tie at the first step rounds down (emulator-core
        // `mono_line_shallow_diagonal_matches_silicon_half_pixel_tie_break`).
        // A centre-sampled band lit (1,0) there instead.
        let log = [entry(0x40, vec![0x40ff_ffff, xy(0, 0), xy(4, 2)])];
        let mut translator = Translator::new();
        let frame = translator.translate(&log);

        assert_eq!(frame.total(), 18);
        let corners: Vec<[i16; 2]> = quad_positions(frame.vertices)
            .chunks(6)
            .flat_map(|q| [q[0], q[4]])
            .collect();
        assert_eq!(
            corners,
            vec![[0, 0], [1, 1], [1, 1], [3, 2], [3, 2], [5, 3]]
        );
    }

    #[test]
    fn zero_length_mono_line_plots_one_pixel() {
        let log = [entry(0x40, vec![0x40ff_ffff, xy(10, 10), xy(10, 10)])];
        let mut translator = Translator::new();
        let frame = translator.translate(&log);

        assert_eq!(frame.total(), 6);
        assert_eq!(
            quad_positions(frame.vertices),
            vec![[10, 10], [11, 10], [10, 11], [11, 10], [11, 11], [10, 11]]
        );
    }

    #[test]
    fn zero_length_shaded_line_plots_one_pixel() {
        // CPU shaded walker plots one pixel then breaks.
        let log = [entry(
            0x50,
            vec![0x5000_00ff, xy(10, 10), 0x0000_ff00, xy(10, 10)],
        )];
        let mut translator = Translator::new();
        let frame = translator.translate(&log);

        assert_eq!(frame.total(), 6);
        assert_eq!(
            quad_positions(frame.vertices),
            vec![[10, 10], [11, 10], [10, 11], [11, 10], [11, 11], [10, 11]]
        );
        for v in frame.vertices {
            assert_eq!(v.color, [0xff, 0x00, 0x00, 0xff]);
        }
    }

    #[test]
    fn shaded_line_steps_its_colour_per_pixel() {
        // Red at (0,0) to green at (0,10). The walker starts at the
        // endpoint with the larger y (it orders endpoints by x, ties
        // swapped), so the first pixel plotted is green.
        let log = [entry(
            0x50,
            vec![0x5000_00ff, xy(0, 0), 0x0000_ff00, xy(0, 10)],
        )];
        let mut translator = Translator::new();
        let frame = translator.translate(&log);

        // Eleven pixels of eleven different colours: one quad each.
        assert_eq!(frame.total(), 66);
        let quads: Vec<(i16, [u8; 4])> = frame
            .vertices
            .chunks(6)
            .map(|q| (q[0].pos[1], q[0].color))
            .collect();
        assert_eq!(quads.first(), Some(&(10, [0x00, 0xff, 0x00, 0xff])));
        assert_eq!(quads.last(), Some(&(0, [0xff, 0x00, 0x00, 0xff])));
        // Red rises and green falls by whole steps all the way along.
        for pair in quads.windows(2) {
            assert!(pair[1].1[0] > pair[0].1[0] && pair[1].1[1] < pair[0].1[1]);
        }
    }

    #[test]
    fn semi_trans_line_routes_through_tpage_blend_kind() {
        // E1 selects Add (bits 5-6 = 1); cmd bit 25 arms semi-trans.
        let log = [
            entry(0xe1, vec![0xe100_0020]),
            entry(0x42, vec![0x42ff_ffff, xy(0, 0), xy(10, 0)]),
        ];
        let mut translator = Translator::new();
        let frame = translator.translate(&log);

        assert_eq!(frame.runs.len(), 1);
        assert_eq!(frame.runs[0].kind, BlendKind::Add);
    }

    #[test]
    fn mono_polyline_emits_one_band_per_segment() {
        let log = [entry(
            0x48,
            vec![
                0x48ff_ffff,
                xy(0, 0),
                xy(10, 0),
                xy(10, 10), // continuation vertex from the cmd_log capture
            ],
        )];
        let mut translator = Translator::new();
        let frame = translator.translate(&log);

        // Two segments x 6 vertices.
        assert_eq!(frame.total(), 12);
        assert_eq!(frame.runs.len(), 1);
        assert_eq!(frame.runs[0].count, 12);
    }

    /// The CPU's pixels of a triangle (`tri_raster_setup` spans), as a set.
    fn cpu_pixels(v: [(i32, i32); 3]) -> std::collections::BTreeSet<(i32, i32)> {
        let mut out = std::collections::BTreeSet::new();
        if let Some(setup) =
            emulator_core::gpu::tri_raster_setup(v, [(0, 0, 0); 3], [(0, 0); 3], false)
        {
            for (y0, y1, mut lx, ls, mut rx, rs) in setup.parts {
                for y in y0..y1 {
                    let (x0, x1) = (
                        emulator_core::gpu::tri_span_x(lx),
                        emulator_core::gpu::tri_span_x(rx),
                    );
                    out.extend((x0..x1).map(|x| (x, y)));
                    lx += ls;
                    rx += rs;
                }
            }
        }
        out
    }

    fn host_samples(v: [(i32, i32); 3], scale: u32) -> std::collections::BTreeSet<(i32, i32)> {
        host_sample_spans(v, scale, full_clip())
            .unwrap_or_default()
            .into_iter()
            .flat_map(|(y, x0, x1)| (x0..x1).map(move |x| (x, y)))
            .collect()
    }

    /// At scale 3 the centre sample of each 3x3 block is the CPU's pixel
    /// corner, so the host samples taken there are the CPU's pixels: the
    /// exact rule decides every tie like the CPU, including on edges that
    /// leave VRAM. Random small triangles, many with vertex ties.
    #[test]
    fn host_sample_spans_match_the_cpu_at_the_scale_3_centres() {
        let mut seed = 0x2545_f491_u32;
        let mut next = |n: i32| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            (seed % n as u32) as i32 - n / 2
        };
        let mut checked = 0;
        for _ in 0..4000 {
            let v = [
                (64 + next(80), 64 + next(80)),
                (64 + next(80), 64 + next(80)),
                (64 + next(80), 64 + next(80)),
            ];
            let area =
                (v[1].0 - v[0].0) * (v[2].1 - v[0].1) - (v[1].1 - v[0].1) * (v[2].0 - v[0].0);
            if area == 0 {
                continue;
            }
            let centres: std::collections::BTreeSet<(i32, i32)> = host_samples(v, 3)
                .into_iter()
                .filter(|&(x, y)| x % 3 == 1 && y % 3 == 1)
                .map(|(x, y)| (x / 3, y / 3))
                .collect();
            let cpu: std::collections::BTreeSet<(i32, i32)> = cpu_pixels(v)
                .into_iter()
                .filter(|&(x, y)| x >= 0 && y >= 0)
                .collect();
            assert_eq!(centres, cpu, "{v:?}");
            checked += 1;
        }
        assert!(checked > 3000);
    }

    /// Two triangles sharing an edge split its host samples: at scales 2 to 4
    /// no sample is covered twice and the union is the quad's coverage.
    #[test]
    fn host_sample_spans_of_triangles_sharing_an_edge_tile() {
        let quads = [
            [(160, 235), (-18, 209), (69, 148), (75, 148)],
            [(37, 17), (103, -148), (141, 358), (10, 200)],
            [(0, 0), (40, 3), (17, 50), (-9, 31)],
            [(5, 5), (5, 60), (90, 60), (90, 5)],
        ];
        for q in quads {
            // Triangles (a, b, c) and (a, c, d) share the edge a-c.
            let (t1, t2) = ([q[0], q[1], q[2]], [q[0], q[2], q[3]]);
            for scale in 2..=4 {
                let (s1, s2) = (host_samples(t1, scale), host_samples(t2, scale));
                assert!(s1.is_disjoint(&s2), "{q:?} scale {scale}: double samples");
                // Along the shared edge the samples right beside it are
                // covered, on one side or the other.
                let union: std::collections::BTreeSet<_> = s1.union(&s2).collect();
                let o = i64::from(scale == 3);
                let (a, c) = (q[0], q[2]);
                let (ay, cy) = (
                    i64::from(scale) * i64::from(a.1) + o,
                    i64::from(scale) * i64::from(c.1) + o,
                );
                // The middle half of the edge, where both triangles are wide.
                let (lo, hi) = (ay.min(cy), ay.max(cy));
                for y in (lo + (hi - lo) / 4).max(0)..hi - (hi - lo) / 4 {
                    let ax = i64::from(scale) * i64::from(a.0) + o;
                    let cx = i64::from(scale) * i64::from(c.0) + o;
                    let x = ax + (cx - ax) * (y - ay) / (cy - ay);
                    if x < 1 {
                        continue;
                    }
                    for dx in -1..=1 {
                        let p = ((x + dx) as i32, y as i32);
                        assert!(union.contains(&p), "{q:?} scale {scale}: gap at {p:?}");
                    }
                }
            }
        }
    }
}
