//! The picture of the Mac's screen, and the decoders that update it.

use anyhow::{bail, ensure, Context, Result};
use flate2::{Decompress, FlushDecompress, Status};

pub type Rgba = [u8; 4];

/// Largest screen side we accept, to keep a broken server from exhausting memory.
pub const MAX_SIDE: usize = 16384;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
}

impl Rect {
    pub fn union(self, o: Rect) -> Rect {
        let (x, y) = (self.x.min(o.x), self.y.min(o.y));
        let right = (self.x + self.w).max(o.x + o.w);
        let bottom = (self.y + self.h).max(o.y + o.h);
        Rect { x, y, w: right - x, h: bottom - y }
    }
}

#[derive(Default)]
pub struct Framebuffer {
    pub w: usize,
    pub h: usize,
    pub pixels: Vec<Rgba>,
    /// The part changed since the window last drew it.
    pub dirty: Option<Rect>,
}

impl Framebuffer {
    pub fn resize(&mut self, w: usize, h: usize) -> Result<()> {
        ensure!(
            (1..=MAX_SIDE).contains(&w) && (1..=MAX_SIDE).contains(&h),
            "The Mac reported an unusable screen size ({w} x {h})."
        );
        if (w, h) == (self.w, self.h) {
            return Ok(());
        }
        // Stretch the old picture to fit, so there's no black flash before the new one arrives.
        let mut pixels = Vec::with_capacity(w * h);
        for y in 0..h {
            if self.pixels.is_empty() {
                pixels.resize(w * h, [0, 0, 0, 255]);
                break;
            }
            let row = y * self.h / h * self.w;
            pixels.extend((0..w).map(|x| self.pixels[row + x * self.w / w]));
        }
        self.w = w;
        self.h = h;
        self.pixels = pixels;
        self.dirty = Some(Rect { x: 0, y: 0, w, h });
        Ok(())
    }

    fn mark(&mut self, r: Rect) {
        if r.w > 0 && r.h > 0 {
            self.dirty = Some(self.dirty.map_or(r, |d| d.union(r)));
        }
    }

    pub fn check(&self, r: Rect) -> Result<()> {
        ensure!(
            r.x + r.w <= self.w && r.y + r.h <= self.h,
            "The Mac sent an update outside the screen."
        );
        Ok(())
    }

    /// Raw pixels: 4 bytes each, in blue, green, red, unused order.
    pub fn raw(&mut self, r: Rect, data: &[u8]) -> Result<()> {
        self.check(r)?;
        ensure!(data.len() >= r.w * r.h * 4, "The Mac sent an incomplete update.");
        if r.w == 0 {
            return Ok(());
        }
        for (row, src) in data.chunks_exact(r.w * 4).take(r.h).enumerate() {
            let start = (r.y + row) * self.w + r.x;
            for (dst, s) in self.pixels[start..start + r.w].iter_mut().zip(src.chunks_exact(4)) {
                *dst = [s[2], s[1], s[0], 255];
            }
        }
        self.mark(r);
        Ok(())
    }

    /// Copy a block from elsewhere on the screen. The areas may overlap.
    pub fn copy(&mut self, r: Rect, from_x: usize, from_y: usize) -> Result<()> {
        self.check(r)?;
        self.check(Rect { x: from_x, y: from_y, ..r })?;
        let mut move_row = |row: usize| {
            let src = (from_y + row) * self.w + from_x;
            let dst = (r.y + row) * self.w + r.x;
            self.pixels.copy_within(src..src + r.w, dst);
        };
        if from_y < r.y {
            (0..r.h).rev().for_each(&mut move_row);
        } else {
            (0..r.h).for_each(&mut move_row);
        }
        self.mark(r);
        Ok(())
    }

    /// ZRLE: the (already inflated) data is a series of 64x64 tiles.
    pub fn zrle(&mut self, r: Rect, data: &[u8]) -> Result<()> {
        self.check(r)?;
        let mut input = Bytes(data);
        let mut tile = [[0u8; 4]; 64 * 64];
        for ty in (0..r.h).step_by(64) {
            for tx in (0..r.w).step_by(64) {
                let (tw, th) = ((r.w - tx).min(64), (r.h - ty).min(64));
                decode_tile(&mut input, &mut tile[..tw * th], tw)?;
                for (row, src) in tile[..tw * th].chunks_exact(tw).enumerate() {
                    let start = (r.y + ty + row) * self.w + r.x + tx;
                    self.pixels[start..start + tw].copy_from_slice(src);
                }
            }
        }
        self.mark(r);
        Ok(())
    }
}

fn decode_tile(input: &mut Bytes, out: &mut [Rgba], width: usize) -> Result<()> {
    let kind = input.u8()?;
    match kind {
        0 => {
            for px in out {
                *px = input.pixel()?;
            }
        }
        1 => out.fill(input.pixel()?),
        2..=16 => {
            let palette = input.palette(kind as usize)?;
            let bits = match kind {
                2 => 1,
                3..=4 => 2,
                _ => 4,
            };
            let mask = (1u8 << bits) - 1;
            for row in out.chunks_exact_mut(width) {
                // Every row starts on a fresh byte.
                let packed = input.take((width * bits).div_ceil(8))?;
                for (i, px) in row.iter_mut().enumerate() {
                    let bit = i * bits;
                    let index = packed[bit / 8] >> (8 - bits - bit % 8) & mask;
                    *px = *palette.get(index as usize).context(BAD)?;
                }
            }
        }
        128 => {
            let mut pos = 0;
            while pos < out.len() {
                let colour = input.pixel()?;
                let run = input.run_length()?;
                fill_run(out, &mut pos, run, colour)?;
            }
        }
        130..=255 => {
            let palette = input.palette(kind as usize - 128)?;
            let mut pos = 0;
            while pos < out.len() {
                let index = input.u8()?;
                let run = if index & 0x80 != 0 { input.run_length()? } else { 1 };
                let colour = *palette.get((index & 0x7f) as usize).context(BAD)?;
                fill_run(out, &mut pos, run, colour)?;
            }
        }
        _ => bail!(BAD),
    }
    Ok(())
}

const BAD: &str = "The Mac sent a damaged screen update.";

fn fill_run(out: &mut [Rgba], pos: &mut usize, run: usize, colour: Rgba) -> Result<()> {
    out.get_mut(*pos..*pos + run).context(BAD)?.fill(colour);
    *pos += run;
    Ok(())
}

struct Bytes<'a>(&'a [u8]);

impl<'a> Bytes<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(n).context(BAD)?;
        self.0 = tail;
        Ok(head)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    /// Our pixel format has an unused top byte, so ZRLE sends only 3 bytes per pixel.
    fn pixel(&mut self) -> Result<Rgba> {
        let b = self.take(3)?;
        Ok([b[2], b[1], b[0], 255])
    }

    fn palette(&mut self, n: usize) -> Result<Vec<Rgba>> {
        (0..n).map(|_| self.pixel()).collect()
    }

    fn run_length(&mut self) -> Result<usize> {
        let mut run = 1;
        loop {
            let b = self.u8()?;
            run += b as usize;
            if b != 255 {
                return Ok(run);
            }
        }
    }
}

/// A zlib stream that carries on across updates, as VNC requires.
pub struct Inflater(Decompress);

impl Default for Inflater {
    fn default() -> Self {
        Self(Decompress::new(true))
    }
}

impl Inflater {
    /// `limit` is the most output this update could honestly need.
    pub fn inflate(&mut self, mut input: &[u8], limit: usize) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(limit + 64);
        loop {
            if out.len() == out.capacity() {
                out.reserve(out.len().max(4096));
            }
            let (in_before, out_before) = (self.0.total_in(), out.len());
            let status =
                self.0.decompress_vec(input, &mut out, FlushDecompress::Sync).context(BAD)?;
            input = &input[(self.0.total_in() - in_before) as usize..];
            ensure!(out.len() <= limit, BAD);
            let stalled = out.len() == out_before && self.0.total_in() == in_before;
            let room_left = out.len() < out.capacity();
            if status == Status::StreamEnd || (input.is_empty() && room_left) {
                return Ok(out);
            }
            ensure!(!(stalled && room_left), BAD);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compress, Compression, FlushCompress};

    fn fb(w: usize, h: usize) -> Framebuffer {
        let mut f = Framebuffer::default();
        f.resize(w, h).unwrap();
        f.dirty = None;
        f
    }

    const RED: Rgba = [255, 0, 0, 255];
    const BLUE: Rgba = [0, 0, 255, 255];
    const RED_BGR: [u8; 3] = [0, 0, 255];
    const BLUE_BGR: [u8; 3] = [255, 0, 0];

    #[test]
    fn raw_converts_colour_order_and_marks_dirty() {
        let mut f = fb(4, 4);
        let r = Rect { x: 1, y: 2, w: 2, h: 1 };
        f.raw(r, &[0, 0, 255, 0, 255, 0, 0, 0]).unwrap();
        assert_eq!(f.pixels[2 * 4 + 1], RED);
        assert_eq!(f.pixels[2 * 4 + 2], BLUE);
        assert_eq!(f.dirty, Some(r));
    }

    #[test]
    fn out_of_bounds_updates_are_refused() {
        let mut f = fb(4, 4);
        let r = Rect { x: 3, y: 0, w: 2, h: 1 };
        assert!(f.raw(r, &[0; 8]).is_err());
        assert!(f.zrle(r, &[1, 0, 0, 0]).is_err());
        assert!(f.copy(Rect { x: 0, y: 0, w: 2, h: 1 }, 3, 0).is_err());
    }

    #[test]
    fn overlapping_copy_keeps_the_original_rows() {
        for (from, to) in [(0, 1), (1, 0)] {
            let mut f = fb(1, 4);
            for (i, p) in f.pixels.iter_mut().enumerate() {
                *p = [i as u8, 0, 0, 255];
            }
            f.copy(Rect { x: 0, y: to, w: 1, h: 3 }, 0, from).unwrap();
            let got: Vec<u8> = f.pixels[to..to + 3].iter().map(|p| p[0]).collect();
            assert_eq!(got, (from as u8..from as u8 + 3).collect::<Vec<_>>());
        }
    }

    #[test]
    fn resizing_keeps_a_stretched_copy() {
        let mut f = fb(2, 1);
        f.pixels = vec![RED, BLUE];
        f.resize(4, 2).unwrap();
        assert_eq!(f.pixels, [RED, RED, BLUE, BLUE, RED, RED, BLUE, BLUE]);
    }

    #[test]
    fn zrle_tile_kinds() {
        let whole = Rect { x: 0, y: 0, w: 3, h: 2 };
        let cat = |parts: &[&[u8]]| parts.concat();
        let expect = [RED, BLUE, RED, RED, BLUE, RED];
        let cases = [
            ("packed palette", cat(&[&[2], &RED_BGR, &BLUE_BGR, &[0b0100_0000, 0b0100_0000]])),
            (
                "palette rle",
                cat(&[&[130], &RED_BGR, &BLUE_BGR, &[0, 1, 0x80, 1, 1, 0]]),
            ),
            (
                "plain rle",
                cat(&[
                    &[128], &RED_BGR, &[0], &BLUE_BGR, &[0], &RED_BGR, &[1], &BLUE_BGR, &[0],
                    &RED_BGR, &[0],
                ]),
            ),
            (
                "raw",
                cat(&[&[0], &RED_BGR, &BLUE_BGR, &RED_BGR, &RED_BGR, &BLUE_BGR, &RED_BGR]),
            ),
        ];
        for (name, data) in cases {
            let mut f = fb(3, 2);
            f.zrle(whole, &data).unwrap();
            assert_eq!(f.pixels, expect, "{name}");
        }
    }

    #[test]
    fn zrle_solid_tiles_cover_screens_larger_than_a_tile() {
        let mut f = fb(65, 1);
        let data = [&[1][..], &RED_BGR, &[1], &BLUE_BGR].concat();
        f.zrle(Rect { x: 0, y: 0, w: 65, h: 1 }, &data).unwrap();
        assert_eq!((f.pixels[63], f.pixels[64]), (RED, BLUE));
    }

    #[test]
    fn damaged_zrle_is_an_error_not_a_crash() {
        let whole = Rect { x: 0, y: 0, w: 3, h: 2 };
        let bad: &[&[u8]] =
            &[&[], &[17], &[1, 0], &[128, 0, 0, 0, 255, 255, 0], &[130, 0, 0, 0, 0, 0, 0, 9]];
        for data in bad {
            assert!(fb(3, 2).zrle(whole, data).is_err(), "{data:?}");
        }
    }

    #[test]
    fn inflater_continues_one_stream_across_updates() {
        let mut c = Compress::new(Compression::default(), true);
        let mut inf = Inflater::default();
        for n in [10usize, 100_000, 3] {
            let plain: Vec<u8> = (0..n).map(|i| (i * i % 251) as u8).collect();
            let mut packed = Vec::with_capacity(n * 2 + 100);
            c.compress_vec(&plain, &mut packed, FlushCompress::Sync).unwrap();
            assert_eq!(inf.inflate(&packed, n).unwrap(), plain);
        }
    }

    #[test]
    fn inflater_refuses_oversized_output() {
        let mut c = Compress::new(Compression::default(), true);
        let mut packed = Vec::with_capacity(100_000);
        c.compress_vec(&vec![0; 1_000_000], &mut packed, FlushCompress::Sync).unwrap();
        assert!(Inflater::default().inflate(&packed, 1000).is_err());
    }
}
