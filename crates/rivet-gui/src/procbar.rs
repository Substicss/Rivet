//! The file process bar: a strip where every file (or, for a single big
//! file, every chunk) is a block that fills as it moves through download ->
//! extract -> write -> done, coloured by stage. Rendered into a pixel buffer
//! that the window blits in one call.
//!
//! Pure code (no Win32), so it is unit-tested.

use crate::theme::Palette;
use rivet_core::items::{ByteMap, ItemStage, ItemsView, MAP_BLOCKS, block_size};

/// Height of the thin download band along the top, in pixels.
pub const BAND: usize = 3;

pub fn stage_color(p: &Palette, s: ItemStage) -> u32 {
    match s {
        ItemStage::Pending => p.pending,
        ItemStage::Download => p.download,
        ItemStage::Extract => p.extract,
        ItemStage::Write => p.write,
        ItemStage::Done => p.done,
        ItemStage::Skipped => p.skipped,
        ItemStage::Failed => p.failed,
    }
}

fn fill_rect(px: &mut [u32], w: usize, x0: usize, x1: usize, y0: usize, y1: usize, c: u32) {
    let h = px.len() / w.max(1);
    for y in y0..y1.min(h) {
        let row = &mut px[y * w..(y + 1) * w];
        for p in &mut row[x0.min(w)..x1.min(w)] {
            *p = c;
        }
    }
}

/// Cumulative sizes for laying files out by bytes: `cum[i]` = start of file
/// `i`; the last element is the total. Empty files get a 1-byte share so
/// they still exist on the strip.
pub fn layout(view: &ItemsView) -> Vec<u64> {
    let mut cum = Vec::with_capacity(view.len() + 1);
    let mut t = 0u64;
    for i in 0..view.len() {
        cum.push(t);
        t += view.size(i).max(1);
    }
    cum.push(t);
    cum
}

/// One block per file, widths proportional to size. `cum` comes from
/// [`layout`] for the same view. `band`: fraction of the source received per
/// column (download progress of the archive), drawn along the top.
pub fn render_items(
    px: &mut [u32],
    w: usize,
    h: usize,
    view: &ItemsView,
    cum: &[u64],
    band: Option<&[f32]>,
    p: &Palette,
) {
    px.fill(p.track);
    let n = cum.len().saturating_sub(1).min(view.len());
    let total = cum.last().copied().unwrap_or(0);
    if n == 0 || total == 0 || w == 0 {
        return;
    }
    let top = if band.is_some() { BAND + 1 } else { 0 };
    let x_of = |b: u64| ((b as u128 * w as u128) / total as u128) as usize;
    let mut painted = usize::MAX;
    for i in 0..n {
        let (x0, x1) = (x_of(cum[i]), x_of(cum[i + 1]).max(x_of(cum[i]) + 1));
        // Many small files can share a column: the first one in it stands
        // for the rest (that keeps 500k files cheap to draw).
        if x1 - x0 <= 1 && x0 == painted {
            continue;
        }
        painted = x0;
        let s = view.stage(i);
        let size = view.size(i);
        let done = view.done(i).min(size);
        let c = stage_color(p, s);
        let gap = usize::from(x1 - x0 >= 4);
        let x1 = x1 - gap;
        match s {
            ItemStage::Download | ItemStage::Extract => {
                let frac = if size == 0 {
                    0.0
                } else {
                    done as f64 / size as f64
                };
                let xm = x0 + ((x1 - x0) as f64 * frac).round() as usize;
                fill_rect(px, w, x0, xm, top, h, c);
                fill_rect(px, w, xm, x1, top, h, p.pending);
            }
            _ => fill_rect(px, w, x0, x1, top, h, c),
        }
    }
    if let Some(b) = band {
        draw_band(px, w, b, p);
    }
}

fn draw_band(px: &mut [u32], w: usize, band: &[f32], p: &Palette) {
    for x in 0..w {
        let f = band.get(x * band.len() / w.max(1)).copied().unwrap_or(0.0);
        let c = if f >= 0.999 {
            p.download
        } else if f > 0.0 {
            p.band_partial
        } else {
            p.track
        };
        for y in 0..BAND {
            px[y * w + x] = c;
        }
    }
}

/// Fraction received per byte-map block (for the band over an archive).
pub fn band_from_map(map: &ByteMap, total: u64) -> Vec<f32> {
    if total == 0 || total == u64::MAX {
        return Vec::new();
    }
    let bs = block_size(total);
    (0..MAP_BLOCKS)
        .map(|b| {
            let len = bs.min(total.saturating_sub(b as u64 * bs));
            if len == 0 {
                1.0
            } else {
                (map.block(b).0 as f64 / len as f64).min(1.0) as f32
            }
        })
        .collect()
}

/// One big file: blocks of the byte map. Received but not written is the
/// download colour, on disk is the write colour, verified (or finished
/// without a hash) is done.
pub fn render_map(
    px: &mut [u32],
    w: usize,
    h: usize,
    map: &ByteMap,
    total: u64,
    verified_upto: u64,
    p: &Palette,
) {
    px.fill(p.track);
    if total == 0 || total == u64::MAX || w == 0 {
        return;
    }
    let bs = block_size(total);
    let blocks = total.div_ceil(bs).min(MAP_BLOCKS as u64) as usize;
    for b in 0..blocks {
        let x0 = b * w / blocks;
        let x1 = ((b + 1) * w / blocks).max(x0 + 1);
        let gap = usize::from(x1 - x0 >= 4);
        let x1 = x1 - gap;
        let start = b as u64 * bs;
        let len = bs.min(total - start);
        let (recv, wrote) = map.block(b);
        let (recv, wrote) = (recv.min(len), wrote.min(len));
        if start + len <= verified_upto {
            fill_rect(px, w, x0, x1, 0, h, p.done);
            continue;
        }
        if wrote >= len {
            fill_rect(px, w, x0, x1, 0, h, p.write);
            continue;
        }
        // Partly there: fill from the left by how much has arrived.
        let f = recv.max(wrote) as f64 / len as f64;
        let xm = x0 + ((x1 - x0) as f64 * f).round() as usize;
        fill_rect(px, w, x0, xm, 0, h, p.download);
        fill_rect(px, w, xm, x1, 0, h, p.pending);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rivet_core::items::Items;

    fn pal() -> Palette {
        crate::theme::palette(false)
    }

    #[test]
    fn blocks_follow_stages_and_sizes() {
        let it = Items::new();
        it.prefill([("a", 300), ("b", 100)]);
        it.set_stage(0, ItemStage::Done);
        it.set_stage(1, ItemStage::Extract);
        it.add_done(1, 50);
        let v = it.view();
        let cum = layout(&v);
        assert_eq!(cum, [0, 300, 400]);
        let (w, h) = (40, 4);
        let mut px = vec![0; w * h];
        let p = pal();
        render_items(&mut px, w, h, &v, &cum, None, &p);
        assert_eq!(px[0], p.done);
        assert_eq!(px[29], p.track, "gap between blocks");
        // b spans 30..40 (gap at 39): half done.
        assert_eq!(px[31], p.extract);
        assert_eq!(px[37], p.pending);
    }

    #[test]
    fn a_band_shows_the_archive_download() {
        let it = Items::new();
        it.prefill([("a", 10)]);
        let v = it.view();
        let cum = layout(&v);
        let (w, h) = (10, 8);
        let mut px = vec![0; w * h];
        let p = pal();
        render_items(&mut px, w, h, &v, &cum, Some(&[1.0, 0.0]), &p);
        assert_eq!(px[0], p.download);
        assert_eq!(px[9], p.track);
        assert_eq!(px[(BAND + 1) * w], p.pending, "file below the band");
    }

    #[test]
    fn byte_map_blocks() {
        let m = ByteMap::default();
        let total = MAP_BLOCKS as u64 * 10;
        m.received(total, 0, 25); // blocks 0, 1 full, 2 half
        m.written(total, 0, 10); // block 0 on disk
        let p = pal();
        let w = MAP_BLOCKS;
        let mut px = vec![0; w];
        render_map(&mut px, w, 1, &m, total, 0, &p);
        assert_eq!(px[0], p.write);
        assert_eq!(px[1], p.download);
        assert_eq!(px[3], p.pending);
        render_map(&mut px, w, 1, &m, total, 10, &p);
        assert_eq!(px[0], p.done, "verified");
        let band = band_from_map(&m, total);
        assert_eq!(band[0], 1.0);
        assert_eq!(band[2], 0.5);
    }

    #[test]
    fn half_a_million_files_render_fast_enough() {
        let it = Items::new();
        let names: Vec<String> = (0..500_000).map(|i| format!("d/{i}.bin")).collect();
        it.prefill(names.iter().map(|n| (n.as_str(), 1000)));
        let v = it.view();
        let cum = layout(&v);
        let (w, h) = (900, 22);
        let mut px = vec![0; w * h];
        let t0 = std::time::Instant::now();
        render_items(&mut px, w, h, &v, &cum, None, &pal());
        // Debug builds are much slower than release; this is a sanity bound.
        assert!(t0.elapsed().as_millis() < 1500, "{:?}", t0.elapsed());
    }
}
