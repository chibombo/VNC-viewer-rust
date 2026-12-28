//! Apple's own additions to VNC, which make a Mac push updates as they happen, send its pointer
//! separately, and draw the screen at the size of our window.
//!
//! Apple doesn't document these. The formats follow the measurements published with zDesk
//! (remotex) by Andrew Chen under the MIT license; see THIRD-PARTY.md.

use anyhow::{ensure, Context, Result};
use std::collections::HashMap;

use crate::decode::{Inflater, Rgba};

pub const VERSION: &[u8; 12] = b"RFB 003.889\n";

pub const ENC_POINTER_POSITION: i32 = 1100;
pub const ENC_DISPLAY_INFO: i32 = 1101;
pub const ENC_CURSOR: i32 = 1104;
pub const ENC_LAYOUT: i32 = 1105;
pub const ENC_VENDOR_KEYS: i32 = 1107;
pub const ENC_KEYBOARD: i32 = 1109;

const SCROLL_MESSAGE: u8 = 0x17;

/// What the Mac says about itself when we connect.
#[derive(Debug, Clone, PartialEq)]
pub struct ServerInfo {
    pub name: String,
    pub observe_only: bool,
    pub capture_blocked: bool,
    /// It accepts smooth scrolling in points.
    pub scrolls: bool,
}

/// In Apple's version, the desktop name field starts with 22 bytes of flags.
pub fn parse_server_info(block: &[u8]) -> Option<ServerInfo> {
    let head = block.get(..22)?;
    let flags = u32::from_be_bytes(head[2..6].try_into().unwrap());
    if head[..2] != [0, 0] || flags & 0x10 == 0 {
        return None;
    }
    let accepts = |kind: u8| head[6 + kind as usize / 8] >> (7 - kind % 8) & 1 == 1;
    Some(ServerInfo {
        name: String::from_utf8_lossy(&block[22..]).trim_matches('\0').to_string(),
        observe_only: flags & 0x01 != 0,
        capture_blocked: flags & 0x08 != 0,
        scrolls: accepts(SCROLL_MESSAGE),
    })
}

/// Introduce ourselves, then ask for control. The Mac expects exactly this form.
pub fn introduction() -> Vec<u8> {
    let mut m = vec![0u8; 66];
    m[0] = 0x21;
    m[2..4].copy_from_slice(&62u16.to_be_bytes());
    m[4..6].copy_from_slice(&1u16.to_be_bytes());
    // Application id, application version 6.1.0, system version 26.6.2.
    for (at, v) in [(6, 2u32), (10, 6), (14, 1), (22, 26), (26, 6), (30, 2)] {
        m[at..at + 4].copy_from_slice(&v.to_be_bytes());
    }
    // Which messages we can read.
    for (at, v) in [(34, 0xb0), (36, 0x0c), (37, 0x03), (38, 0x90), (44, 0x40)] {
        m[at] = v;
    }
    m.extend([0x0a, 0, 0, 1]);
    m
}

/// Push changes as soon as they happen, without being asked each time.
pub fn push_updates(w: u16, h: u16) -> Vec<u8> {
    let mut m = vec![0x09, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0];
    m.extend(w.to_be_bytes());
    m.extend(h.to_be_bytes());
    m
}

/// Show one display, or all of them together.
pub fn show_display(id: Option<u32>) -> Vec<u8> {
    let mut m = vec![0x0d, id.is_none() as u8, 0, 0];
    m.extend(id.unwrap_or(0).to_be_bytes());
    m
}

/// Have the Mac draw at this fraction of its full resolution.
pub fn set_scale(factor: f64) -> Vec<u8> {
    let mut m = vec![0x08, 0];
    m.extend(factor.to_be_bytes());
    m
}

/// Scroll by a distance in points. Right and down are positive.
pub fn scroll(dx: i32, dy: i32, x: u16, y: u16) -> Vec<u8> {
    const POINTS_PER_LINE: i32 = 10;
    let axes = [-dx, -dy, 0];
    let mut m = vec![SCROLL_MESSAGE, 0, 0, 54, 0, 1, 0, 11];
    for a in axes {
        m.extend(((a / POINTS_PER_LINE) as i16).to_be_bytes());
    }
    for a in axes {
        m.extend(((a as i64 * 65536 / POINTS_PER_LINE as i64) as i32).to_be_bytes());
    }
    for a in axes {
        m.extend(a.to_be_bytes());
    }
    m.extend([0; 12]); // No gesture, no momentum, no count.
    m.extend(2u32.to_be_bytes()); // The distance in points is the one that matters.
    m.extend(x.to_be_bytes());
    m.extend(y.to_be_bytes());
    m
}

#[derive(Debug, Clone, PartialEq)]
pub struct Display {
    pub id: u32,
    pub main: bool,
    /// Size in points, as System Settings shows it.
    pub points: (u16, u16),
}

/// Which displays the Mac has, and what it is sending.
#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    /// Size of the picture we receive.
    pub picture: (u16, u16),
    /// The scale applied to it, from 0 to 1.
    pub scale: f64,
    /// None when all displays are shown together.
    pub current: Option<u32>,
    pub displays: Vec<Display>,
}

impl Layout {
    /// The size the Mac's pointer positions refer to.
    pub fn full_size(&self) -> (f64, f64) {
        (self.picture.0 as f64 / self.scale, self.picture.1 as f64 / self.scale)
    }
}

pub fn parse_layout(b: &[u8]) -> Result<Layout> {
    const HEAD: usize = 0x14;
    const RECORD: usize = 0x38;
    const BAD: &str = "The Mac sent an unreadable display list.";
    ensure!(b.len() >= HEAD, BAD);
    let u16_at = |b: &[u8], i: usize| u16::from_be_bytes([b[i], b[i + 1]]);
    let u32_at = |b: &[u8], i: usize| u32::from_be_bytes(b[i..i + 4].try_into().unwrap());
    let count = u16_at(b, 0x12) as usize;
    ensure!((1..=25).contains(&count) && b.len() >= HEAD + count * RECORD, BAD);

    let records: Vec<&[u8]> = b[HEAD..].chunks_exact(RECORD).take(count).collect();
    let scale = f64::from_be_bytes(records[0][8..16].try_into().unwrap());
    let scale = if scale.is_finite() && scale > 0.0 && scale <= 1.0 { scale } else { 1.0 };
    let mut displays = Vec::new();
    let mut mirrored = Vec::new();
    for r in records {
        let edge = |i| u16_at(r, i) as i16 as i32;
        let origin = (edge(0x14), edge(0x16));
        let flags = u32_at(r, 0x24);
        if flags & 2 != 0 {
            // Mirrored displays show the same thing, so list one of them.
            if mirrored.contains(&origin) {
                continue;
            }
            mirrored.push(origin);
        }
        let size = |from: i32, to: i32| (to - from).clamp(0, u16::MAX as i32) as u16;
        let points = (size(origin.1, edge(0x1a)), size(origin.0, edge(0x18)));
        if points.0 > 0 && points.1 > 0 {
            displays.push(Display { id: u32_at(r, 0x10), main: flags & 1 != 0, points });
        }
    }
    let current = Some(u32_at(b, 0x0a)).filter(|&id| id != u32::MAX);
    Ok(Layout { picture: (u16_at(b, 6), u16_at(b, 8)), scale, current, displays })
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Shape {
    pub w: usize,
    pub h: usize,
    pub hot_x: usize,
    pub hot_y: usize,
    pub pixels: Vec<Rgba>,
}

/// The Mac sends each pointer shape once, then refers to it by number.
#[derive(Default)]
pub struct CursorCache(HashMap<u32, Shape>);

impl CursorCache {
    /// None when the Mac refers to a shape it never sent; keep the current one then.
    pub fn accept(
        &mut self,
        id: u32,
        (hot_x, hot_y): (usize, usize),
        (w, h): (usize, usize),
        packed: &[u8],
    ) -> Result<Option<Shape>> {
        if packed.is_empty() {
            return Ok(self.0.get(&id).cloned());
        }
        ensure!((1..=1024).contains(&w) && (1..=1024).contains(&h), "The Mac sent an odd pointer.");
        let raw = Inflater::default().inflate(packed, w * h * 5)?;
        let (colour, alpha) = raw.split_at_checked(w * h * 4).context("Incomplete pointer.")?;
        ensure!(alpha.len() == w * h, "Incomplete pointer.");
        let pixels =
            colour.chunks_exact(4).zip(alpha).map(|(p, &a)| [p[2], p[1], p[0], a]).collect();
        let shape = Shape { w, h, hot_x, hot_y, pixels };
        if self.0.len() < 512 {
            self.0.insert(id, shape.clone());
        }
        Ok(Some(shape))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(scale: f64, current: u32, displays: &[(u32, u32, [u16; 4])]) -> Vec<u8> {
        let mut b = vec![0u8; 0x14];
        b[1] = 5;
        b[6..8].copy_from_slice(&1512u16.to_be_bytes());
        b[8..10].copy_from_slice(&982u16.to_be_bytes());
        b[0x0a..0x0e].copy_from_slice(&current.to_be_bytes());
        b[0x13] = displays.len() as u8;
        for (id, flags, edges) in displays {
            let mut r = vec![0u8; 0x38];
            r[..8].copy_from_slice(&2f64.to_be_bytes());
            r[8..16].copy_from_slice(&scale.to_be_bytes());
            r[16..20].copy_from_slice(&id.to_be_bytes());
            for (i, e) in edges.iter().enumerate() {
                r[0x14 + i * 2..0x16 + i * 2].copy_from_slice(&e.to_be_bytes());
            }
            r[0x24..0x28].copy_from_slice(&flags.to_be_bytes());
            b.extend(r);
        }
        b
    }

    #[test]
    fn reads_a_scaled_retina_layout() {
        let l = parse_layout(&layout(0.5, 1, &[(1, 1, [0, 0, 982, 1512])])).unwrap();
        assert_eq!(l.picture, (1512, 982));
        assert_eq!(l.full_size(), (3024.0, 1964.0));
        assert_eq!(l.current, Some(1));
        assert_eq!(l.displays, [Display { id: 1, main: true, points: (1512, 982) }]);
    }

    #[test]
    fn hides_mirror_copies_and_reads_the_combined_view() {
        let e = [0, 0, 10, 20];
        let l = parse_layout(&layout(1.0, u32::MAX, &[(1, 3, e), (2, 2, e), (3, 0, [0, 20, 10, 40])]))
            .unwrap();
        assert_eq!(l.current, None);
        assert_eq!(l.displays.iter().map(|d| d.id).collect::<Vec<_>>(), [1, 3]);
    }

    #[test]
    fn damaged_layouts_are_errors() {
        let good = layout(1.0, 1, &[(1, 1, [0, 0, 1, 1])]);
        assert!(parse_layout(&good[..good.len() - 1]).is_err());
        assert!(parse_layout(&[0; 3]).is_err());
        assert!(parse_layout(&[0; 0x14]).is_err());
    }

    #[test]
    fn server_info_from_a_real_mac() {
        let mut b = vec![0, 0, 0, 0, 0, 0x12, 0xbf, 0xf6, 0xe7, 0x2f, 0xec];
        b.resize(22, 0);
        b.extend("Alex’s MacBook".bytes());
        let s = parse_server_info(&b).unwrap();
        assert_eq!(s.name, "Alex’s MacBook");
        assert!(s.scrolls && !s.observe_only && !s.capture_blocked);
        assert_eq!(parse_server_info(b"Plain name that is long enough"), None);
    }

    #[test]
    fn messages_have_the_measured_sizes() {
        assert_eq!(introduction().len(), 66 + 4);
        assert_eq!(push_updates(1, 2), [9, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 2]);
        assert_eq!(set_scale(0.5), [8, 0, 0x3f, 0xe0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(show_display(Some(4)), [13, 0, 0, 0, 0, 0, 0, 4]);
        let s = scroll(40, -25, 7, 9);
        assert_eq!(s.len(), 58);
        assert_eq!(s[26..34], [0xff, 0xff, 0xff, 0xd8, 0, 0, 0, 25]);
        assert_eq!(s[54..], [0, 7, 0, 9]);
    }

    #[test]
    fn pointer_shapes_are_remembered() {
        use flate2::{Compress, Compression, FlushCompress};
        let raw = [1, 2, 3, 0, 128];
        let mut packed = Vec::with_capacity(100);
        Compress::new(Compression::default(), true)
            .compress_vec(&raw, &mut packed, FlushCompress::Finish)
            .unwrap();
        let mut c = CursorCache::default();
        let first = c.accept(7, (0, 0), (1, 1), &packed).unwrap().unwrap();
        assert_eq!(first.pixels, [[3, 2, 1, 128]]);
        assert_eq!(c.accept(7, (0, 0), (0, 0), &[]).unwrap(), Some(first));
        assert_eq!(c.accept(8, (0, 0), (0, 0), &[]).unwrap(), None);
    }
}
