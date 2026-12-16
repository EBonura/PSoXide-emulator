//! Textures sampled from pixels drawn earlier in the same command log.
//!
//! The hardware renderer samples textures from an R16Uint copy of VRAM (the
//! sampler texture) that starts each command log as the CPU's VRAM snapshot,
//! while primitives draw into the scaled RGBA8 target. A primitive that
//! samples pixels a previous primitive of the same log drew (a game drawing
//! its framebuffer back over itself to darken it, a render-to-texture effect)
//! has to see those pixels, as it does on the console. The translator keeps a
//! set of the 8x8 VRAM tiles drawn since the sampler texture was last right,
//! and before a textured primitive whose sampled area meets that set it asks
//! the renderer to resolve the tiles it meets from the target back into the
//! sampler texture.
//!
//! Every area here is conservative: a tile is in the drawn set if a primitive
//! may have touched it, and a primitive's sampled area holds every texel and
//! CLUT entry it can read. A tile resolved for nothing costs a little GPU time
//! and reads back what the target holds; a tile missed would sample stale
//! texels.

use crate::primitive::Tpage;
use crate::target::{VRAM_HEIGHT, VRAM_WIDTH};

/// Edge of a tracked tile, in VRAM pixels.
pub(crate) const TILE: u32 = 8;
const TILE_COLS: u32 = VRAM_WIDTH / TILE;
const TILE_ROWS: u32 = VRAM_HEIGHT / TILE;
const _: () = assert!(TILE_COLS == 128 && TILE_ROWS == 64);

/// The tile columns `lo..=hi` as a mask.
fn tile_bits(lo: u32, hi: u32) -> u128 {
    (u128::MAX >> (127 - (hi - lo))) << lo
}

/// Tiles covering `len` pixels from `start` along an axis of `size` pixels,
/// wrapping at its end as VRAM addressing does.
fn span_tiles(start: u32, len: u32, size: u32) -> u128 {
    let tiles = size / TILE;
    if len == 0 {
        return 0;
    }
    if len >= size {
        return tile_bits(0, tiles - 1);
    }
    let start = start % size;
    let end = start + len - 1;
    if end < size {
        tile_bits(start / TILE, end / TILE)
    } else {
        tile_bits(start / TILE, tiles - 1) | tile_bits(0, (end - size) / TILE)
    }
}

/// A set of tiles shaped as every pairing of some tile columns with some tile
/// rows: a rectangle, or a rectangle wrapped around VRAM's edges.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Area {
    cols: u128,
    rows: u64,
}

impl Area {
    /// `w` by `h` pixels from `(x, y)`, wrapping at VRAM's edges.
    pub(crate) fn rect(x: u32, y: u32, w: u32, h: u32) -> Area {
        Area {
            cols: span_tiles(x, w, VRAM_WIDTH),
            rows: span_tiles(y, h, VRAM_HEIGHT) as u64,
        }
    }

    fn is_empty(&self) -> bool {
        self.cols == 0 || self.rows == 0
    }
}

/// Tiles of VRAM, one bit each.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TileSet {
    rows: [u128; TILE_ROWS as usize],
    any: bool,
}

impl Default for TileSet {
    fn default() -> Self {
        TileSet {
            rows: [0; TILE_ROWS as usize],
            any: false,
        }
    }
}

impl TileSet {
    pub(crate) fn is_empty(&self) -> bool {
        !self.any
    }

    pub(crate) fn clear(&mut self) {
        if self.any {
            self.rows = [0; TILE_ROWS as usize];
            self.any = false;
        }
    }

    pub(crate) fn insert(&mut self, area: Area) {
        if area.is_empty() {
            return;
        }
        let mut rows = area.rows;
        while rows != 0 {
            let r = rows.trailing_zeros() as usize;
            rows &= rows - 1;
            self.rows[r] |= area.cols;
        }
        self.any = true;
    }

    /// Add the pixels `x0..=x1` by `y0..=y1` (inside VRAM).
    pub(crate) fn insert_pixels(&mut self, x0: u32, y0: u32, x1: u32, y1: u32) {
        if x1 < x0 || y1 < y0 {
            return;
        }
        self.insert(Area {
            cols: tile_bits(x0 / TILE, x1.min(VRAM_WIDTH - 1) / TILE),
            rows: tile_bits(y0 / TILE, y1.min(VRAM_HEIGHT - 1) / TILE) as u64,
        });
    }

    pub(crate) fn intersects(&self, area: Area) -> bool {
        if !self.any {
            return false;
        }
        let mut rows = area.rows;
        while rows != 0 {
            let r = rows.trailing_zeros() as usize;
            rows &= rows - 1;
            if self.rows[r] & area.cols != 0 {
                return true;
            }
        }
        false
    }

    /// Remove the tiles of `area` from this set and add them to `out`.
    pub(crate) fn take_into(&mut self, area: Area, out: &mut TileSet) {
        if !self.any {
            return;
        }
        let mut rows = area.rows;
        let mut taken = false;
        while rows != 0 {
            let r = rows.trailing_zeros() as usize;
            rows &= rows - 1;
            let hit = self.rows[r] & area.cols;
            if hit != 0 {
                self.rows[r] &= !hit;
                out.rows[r] |= hit;
                taken = true;
            }
        }
        if taken {
            out.any = true;
            self.any = self.rows.iter().any(|&row| row != 0);
        }
    }

    pub(crate) fn union_with(&mut self, other: &TileSet) {
        if !other.any {
            return;
        }
        for (a, b) in self.rows.iter_mut().zip(&other.rows) {
            *a |= *b;
        }
        self.any = true;
    }

    /// The pixel columns `lo..hi` from the first to the last tile of tile
    /// row `row`, if it has any.
    pub(crate) fn row_span(&self, row: u32) -> Option<(u32, u32)> {
        let bits = *self.rows.get(row as usize)?;
        if bits == 0 {
            return None;
        }
        Some((
            bits.trailing_zeros() * TILE,
            (128 - bits.leading_zeros()) * TILE,
        ))
    }

    /// The set as pixel rectangles `[x, y, w, h]`: each run of tiles in a tile
    /// row, grown downwards while the rows below hold the same tiles.
    pub(crate) fn rects(&self) -> Vec<[u32; 4]> {
        let mut out: Vec<[u32; 4]> = Vec::new();
        let mut open: Vec<usize> = Vec::new();
        let mut prev = 0u128;
        for (r, &row) in self.rows.iter().enumerate() {
            let r = r as u32;
            if row != 0 && row == prev {
                for &i in &open {
                    out[i][3] += TILE;
                }
                continue;
            }
            open.clear();
            prev = row;
            let mut bits = row;
            while bits != 0 {
                let lo = bits.trailing_zeros();
                let run = (bits >> lo).trailing_ones();
                bits &= !tile_bits(lo, lo + run - 1);
                open.push(out.len());
                out.push([lo * TILE, r * TILE, run * TILE, TILE]);
            }
        }
        out
    }
}

/// Texel coordinates a primitive can read on one axis, given the extreme
/// values `lo..=hi` it walks before they wrap to 8 bits and the texture
/// window's mask and offset (in texels, as `Tpage` holds them). At most two
/// non-wrapping ranges.
///
/// No margin is added. The CPU rasterizer reads a polygon's texels at pixel
/// corners inside it, where the interpolated coordinate stays within its
/// vertices' (rounded to the nearest texel), and walks a rectangle's texels
/// exactly. A margin would make a texture that starts on the row under a
/// framebuffer (y 240, a common layout) meet the framebuffer's last tile row
/// and resolve once per primitive for nothing. What it does not cover is a
/// scaled target's sub-pixel sampling, which can reach a neighbouring texel
/// at a polygon's edge: a host pixel there may read that texel stale.
fn axis_ranges(lo: i32, hi: i32, mask: u32, offset: u32) -> [Option<(u32, u32)>; 2] {
    let mut out = if hi - lo + 1 >= 256 {
        [Some((0, 255)), None]
    } else {
        let (a, b) = ((lo & 0xff) as u32, (hi & 0xff) as u32);
        if a <= b {
            [Some((a, b)), None]
        } else {
            [Some((a, 255)), Some((0, b))]
        }
    };
    // The window keeps the bits outside `mask` and forces those inside it, so
    // it maps a range monotonically onto another.
    let (m, o) = (mask & 0xff, offset & mask & 0xff);
    for (a, b) in out.iter_mut().flatten() {
        *a = (*a & !m) | o;
        *b = (*b & !m) | o;
    }
    out
}

/// Everything a textured primitive drawn with `tpage` and `clut` can read
/// from VRAM when its texture coordinates run over `u` and `v` (inclusive
/// extremes before 8-bit wrap): the texels and, for indexed depths, the CLUT
/// row.
pub(crate) fn sampled_areas(
    tpage: &Tpage,
    clut: (u32, u32),
    u: (i32, i32),
    v: (i32, i32),
) -> [Area; 2] {
    let shift = match tpage.tex_depth {
        0 => 2,
        1 => 1,
        _ => 0,
    };
    let mut texels = Area::default();
    for (a, b) in axis_ranges(u.0, u.1, tpage.tex_window_mask_x, tpage.tex_window_off_x)
        .into_iter()
        .flatten()
    {
        let x = tpage.tpage_x + (a >> shift);
        texels.cols |= span_tiles(x, (b >> shift) - (a >> shift) + 1, VRAM_WIDTH);
    }
    for (a, b) in axis_ranges(v.0, v.1, tpage.tex_window_mask_y, tpage.tex_window_off_y)
        .into_iter()
        .flatten()
    {
        texels.rows |= span_tiles(tpage.tpage_y + a, b - a + 1, VRAM_HEIGHT) as u64;
    }
    let clut = match tpage.tex_depth {
        0 => Area::rect(clut.0, clut.1, 16, 1),
        1 => Area::rect(clut.0, clut.1, 256, 1),
        _ => Area::default(),
    };
    [texels, clut]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans_wrap_at_the_vram_edges() {
        assert_eq!(span_tiles(0, 8, VRAM_WIDTH), 1);
        assert_eq!(span_tiles(7, 2, VRAM_WIDTH), 0b11);
        assert_eq!(span_tiles(1020, 8, VRAM_WIDTH), 1 | (1 << 127));
        assert_eq!(span_tiles(0, 4096, VRAM_WIDTH), u128::MAX);
        assert_eq!(span_tiles(508, 8, VRAM_HEIGHT), 1 | (1 << 63));
    }

    #[test]
    fn rects_merge_equal_rows_and_split_runs() {
        let mut set = TileSet::default();
        set.insert_pixels(0, 0, 15, 23);
        set.insert_pixels(64, 8, 71, 15);
        let rects = set.rects();
        assert!(rects.contains(&[0, 0, 16, 8]));
        assert!(rects.contains(&[0, 8, 16, 8]));
        assert!(rects.contains(&[64, 8, 8, 8]));
        assert!(rects.contains(&[0, 16, 16, 8]));
        let mut covered = TileSet::default();
        for [x, y, w, h] in rects {
            covered.insert_pixels(x, y, x + w - 1, y + h - 1);
        }
        assert_eq!(covered, set);
    }

    #[test]
    fn row_spans_run_from_the_first_to_the_last_tile() {
        let mut set = TileSet::default();
        set.insert_pixels(16, 8, 23, 15);
        set.insert_pixels(1016, 8, 1023, 15);
        assert_eq!(set.row_span(1), Some((16, 1024)));
        assert_eq!(set.row_span(0), None);
        assert_eq!(set.row_span(64), None);
    }

    #[test]
    fn take_moves_only_the_overlap() {
        let mut drawn = TileSet::default();
        drawn.insert_pixels(0, 0, 319, 239);
        let mut hit = TileSet::default();
        drawn.take_into(Area::rect(300, 200, 100, 100), &mut hit);
        assert!(hit.intersects(Area::rect(310, 230, 1, 1)));
        assert!(!hit.intersects(Area::rect(0, 0, 1, 1)));
        assert!(!drawn.intersects(Area::rect(310, 230, 1, 1)));
        assert!(drawn.intersects(Area::rect(0, 0, 1, 1)));
    }

    #[test]
    fn the_window_and_depth_shape_the_sampled_area() {
        // 15-bit page at (64, 256), U 10..20, V 0..3.
        let tp = Tpage::new(64, 256, 2);
        let [tex, clut] = sampled_areas(&tp, (0, 0), (10, 20), (0, 3));
        assert_eq!(clut, Area::default());
        assert_eq!(tex.cols, span_tiles(64 + 10, 11, VRAM_WIDTH));
        assert_eq!(tex.rows, span_tiles(256, 4, 512) as u64);
        // A walk from V 250 over 10 rows wraps to the page's rows 0..3.
        let [tex, _] = sampled_areas(&tp, (0, 0), (0, 0), (250, 259));
        assert_eq!(
            tex.rows,
            (span_tiles(256 + 250, 6, 512) | span_tiles(256, 4, 512)) as u64
        );
        // A texture on the row under a 240-line framebuffer meets none of it.
        let mut drawn = TileSet::default();
        drawn.insert_pixels(0, 0, 319, 239);
        let [tex, _] = sampled_areas(&Tpage::new(0, 0, 0), (0, 0), (0, 255), (240, 255));
        assert!(!drawn.intersects(tex));
        // 4-bit: four texels per word, plus the 16-entry CLUT.
        let tp = Tpage::new(960, 0, 0);
        let [tex, clut] = sampled_areas(&tp, (1008, 480), (100, 200), (40, 40));
        assert_eq!(clut, Area::rect(1008, 480, 16, 1));
        assert_eq!(
            tex.cols,
            span_tiles(960 + 100 / 4, 200 / 4 - 100 / 4 + 1, VRAM_WIDTH)
        );
        // A window forcing U into 16..31 reads only those texels.
        let mut tp = Tpage::new(0, 0, 2);
        tp.tex_window_mask_x = 0xf0;
        tp.tex_window_off_x = 0x10;
        let [tex, _] = sampled_areas(&tp, (0, 0), (0, 255), (0, 0));
        assert_eq!(tex.cols, span_tiles(16, 16, VRAM_WIDTH));
    }
}
