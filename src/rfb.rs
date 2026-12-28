//! The VNC (RFB) protocol: handshake, incoming updates and outgoing input.

use crate::apple::{self, Layout, ServerInfo};
use crate::auth;
use crate::decode::{Framebuffer, Inflater, Rect, Rgba, MAX_SIDE};
use anyhow::{bail, ensure, Context, Result};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

const SEC_NONE: u8 = 1;
const SEC_VNC_PASSWORD: u8 = 2;
const SEC_APPLE_DH: u8 = 30;

const ENC_RAW: i32 = 0;
const ENC_COPY: i32 = 1;
const ENC_ZLIB: i32 = 6;
const ENC_ZRLE: i32 = 16;
const ENC_DESKTOP_SIZE: i32 = -223;
const ENC_LAST_RECT: i32 = -224;
const ENC_CURSOR: i32 = -239;

/// Best first.
const ENCODINGS: [i32; 6] =
    [ENC_ZRLE, ENC_ZLIB, ENC_COPY, ENC_RAW, ENC_CURSOR, ENC_DESKTOP_SIZE];

/// For a Mac in Apple's mode. It uses the first picture format listed, and only tells us about
/// its displays when both display entries are here.
const APPLE_ENCODINGS: [i32; 11] = [
    ENC_RAW,
    apple::ENC_POINTER_POSITION,
    apple::ENC_DISPLAY_INFO,
    apple::ENC_CURSOR,
    apple::ENC_LAYOUT,
    apple::ENC_VENDOR_KEYS,
    apple::ENC_KEYBOARD,
    ENC_DESKTOP_SIZE,
    ENC_LAST_RECT,
    ENC_ZLIB,
    ENC_ZRLE,
];

/// Mouse positions are sent at most this often. Faster only makes the Mac fall behind.
const MOVE_INTERVAL: Duration = Duration::from_millis(8);

const MAX_CLIPBOARD: usize = 5 * 1024 * 1024;

/// The Mac's mouse pointer.
pub use crate::apple::Shape as Cursor;

/// Running totals, for the performance display.
#[derive(Default, Clone, Copy)]
pub struct Stats {
    pub updates: u64,
    pub bytes: u64,
    pub decoding: Duration,
    /// Time for a message to reach the Mac and come back.
    pub round_trip: Option<Duration>,
}

/// What the connection shares with the window that draws it.
#[derive(Default)]
pub struct Screen {
    pub fb: Framebuffer,
    pub cursor: Cursor,
    /// Goes up each time the pointer changes shape.
    pub cursor_version: u64,
    /// Set once the Mac describes its displays, in Apple's mode only.
    pub layout: Option<Layout>,
    /// The first real picture has arrived.
    pub has_picture: bool,
    pub stats: Stats,
}

pub type SharedScreen = Arc<Mutex<Screen>>;

pub struct Login<'a> {
    pub username: &'a str,
    pub password: &'a str,
    /// A separate Screen Sharing password, if one was set up on the Mac.
    pub vnc_password: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Input {
    Key { keysym: u32, down: bool },
    Pointer { x: u16, y: u16, buttons: u8 },
    CutText(String),
    Refresh { full: bool, w: u16, h: u16 },
    /// Smooth scrolling, for a Mac in Apple's mode.
    Scroll { dx: i32, dy: i32, x: u16, y: u16 },
    /// A complete message from the `apple` module.
    Apple(Vec<u8>),
}

/// The Mac said no to the login, so trying another way won't help.
#[derive(Debug)]
pub struct LoginRefused(String);

impl std::fmt::Display for LoginRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for LoginRefused {}

pub struct Greeting {
    pub name: String,
    /// Present when the Mac is speaking Apple's version of the protocol.
    pub apple: Option<ServerInfo>,
}

pub async fn handshake<S: AsyncRead + AsyncWrite + Unpin>(
    s: &mut S,
    login: Login<'_>,
    screen: &SharedScreen,
    allow_apple: bool,
) -> Result<Greeting> {
    let mut version = [0u8; 12];
    s.read_exact(&mut version).await.context(
        "Nothing answered as a screen sharing server. Check that Screen Sharing is on.",
    )?;
    ensure!(version.starts_with(b"RFB "), "That address answered, but not with Screen Sharing.");
    let minor: u32 =
        std::str::from_utf8(&version[8..11]).ok().and_then(|v| v.parse().ok()).unwrap_or(3);
    // A Mac says 3.889. Answering the same gets Apple's faster mode; 3.8 gets a basic one.
    let use_apple = allow_apple && &version == apple::VERSION;
    let modern = minor >= 7;
    let has_reason = minor >= 8 && !use_apple;
    s.write_all(match minor {
        _ if use_apple => apple::VERSION,
        8.. => b"RFB 003.008\n",
        7 => b"RFB 003.007\n",
        _ => b"RFB 003.003\n",
    })
    .await?;
    s.flush().await?;

    let kind = if modern {
        let count = s.read_u8().await?;
        if count == 0 {
            bail!("The Mac refused the connection: {}", read_reason(s).await?);
        }
        let mut offered = vec![0; count as usize];
        s.read_exact(&mut offered).await?;
        let kind = choose_security(&offered, &login)?;
        s.write_u8(kind).await?;
        s.flush().await?;
        kind
    } else {
        let kind = s.read_u32().await?;
        if kind == 0 {
            bail!("The Mac refused the connection: {}", read_reason(s).await?);
        }
        choose_security(&[u8::try_from(kind).unwrap_or(0)], &login)?
    };

    match kind {
        SEC_APPLE_DH => {
            let generator = s.read_u16().await?;
            let len = s.read_u16().await? as usize;
            ensure!((16..=1024).contains(&len), "The Mac sent an invalid login key.");
            let mut prime = vec![0; len];
            let mut public = vec![0; len];
            s.read_exact(&mut prime).await?;
            s.read_exact(&mut public).await?;
            let reply = auth::apple_dh_response(
                generator,
                &prime,
                &public,
                login.username,
                login.password,
            )?;
            s.write_all(&reply).await?;
            s.flush().await?;
        }
        SEC_VNC_PASSWORD => {
            let mut challenge = [0; 16];
            s.read_exact(&mut challenge).await?;
            let password = login.vnc_password.unwrap_or(login.password);
            s.write_all(&auth::vnc_response(&challenge, password)).await?;
            s.flush().await?;
        }
        _ => {}
    }

    if kind != SEC_NONE || has_reason {
        let result = s
            .read_u32()
            .await
            .context("The Mac closed the connection during login. Check the username and password.")?;
        if result != 0 {
            let reason = if has_reason { read_reason(s).await.unwrap_or_default() } else { String::new() };
            let hint = "Screen Sharing didn't accept the login. Check the password, and that this \
                        user is allowed under Screen Sharing on the Mac.";
            return Err(LoginRefused(if reason.is_empty() {
                hint.into()
            } else {
                format!("{hint} (The Mac said: {reason})")
            })
            .into());
        }
    }

    // 1 shares the screen instead of disconnecting other viewers. 0x80 asks for Apple's details.
    s.write_u8(if use_apple { 0x81 } else { 1 }).await?;
    s.flush().await?;
    let (w, h) = (s.read_u16().await?, s.read_u16().await?);
    s.read_exact(&mut [0u8; 16]).await?; // We choose our own pixel format below.
    let block = read_block(s, 4096).await?;
    let apple = if use_apple {
        let info = apple::parse_server_info(&block).context("This Mac doesn't offer the fast mode.")?;
        if info.capture_blocked {
            return Err(LoginRefused(
                "The Mac isn't allowed to share its screen. Turn Screen Sharing off and on again in \
                 System Settings > General > Sharing."
                    .into(),
            )
            .into());
        }
        Some(info)
    } else {
        None
    };
    let name = apple
        .as_ref()
        .map_or_else(|| String::from_utf8_lossy(&block).into_owned(), |a| a.name.clone());
    screen.lock().unwrap().fb.resize(w as usize, h as usize)?;

    let mut setup = if use_apple { apple::introduction() } else { vec![] };
    setup.extend([0, 0, 0, 0]);
    // 32 bits per pixel, 24 used, little-endian, true colour, 8 bits each, blue lowest.
    setup.extend([32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0]);
    setup.extend([2, 0]);
    let encodings: &[i32] = if use_apple { &APPLE_ENCODINGS } else { &ENCODINGS };
    setup.extend((encodings.len() as u16).to_be_bytes());
    for e in encodings {
        setup.extend(e.to_be_bytes());
    }
    if !use_apple {
        encode(&Input::Refresh { full: true, w, h }, &mut setup);
    }
    s.write_all(&setup).await?;
    s.flush().await?;
    Ok(Greeting { name, apple })
}

fn choose_security(offered: &[u8], login: &Login) -> Result<u8> {
    let has = |k| offered.contains(&k);
    if login.vnc_password.is_some() {
        if has(SEC_VNC_PASSWORD) {
            return Ok(SEC_VNC_PASSWORD);
        }
        bail!(
            "This Mac doesn't accept a separate Screen Sharing password. Clear that field, or turn \
             on the VNC password option under Screen Sharing on the Mac."
        );
    }
    if has(SEC_APPLE_DH) {
        ensure!(!login.username.is_empty(), "Enter your Mac username.");
        return Ok(SEC_APPLE_DH);
    }
    if has(SEC_NONE) {
        return Ok(SEC_NONE);
    }
    if has(SEC_VNC_PASSWORD) {
        // Never answer this with the Mac account password: the scheme is too weak for it.
        bail!(
            "This computer only accepts a separate Screen Sharing password. Enter it under Advanced."
        );
    }
    bail!("The Mac offered no login method this app supports (it offered {offered:?}).")
}

async fn read_reason<S: AsyncRead + Unpin>(s: &mut S) -> Result<String> {
    Ok(String::from_utf8_lossy(&read_block(s, 64 * 1024).await?).into_owned())
}

async fn read_block<S: AsyncRead + Unpin>(s: &mut S, max: usize) -> Result<Vec<u8>> {
    let len = s.read_u32().await? as usize;
    ensure!(len <= max, "The Mac sent more data than expected.");
    let mut data = vec![0; len];
    s.read_exact(&mut data).await?;
    Ok(data)
}

/// What a rectangle changed, besides pixels.
#[derive(PartialEq)]
enum Effect {
    Pixels,
    Other,
    Resized,
    Layout(Layout),
    Last,
}

#[derive(Default)]
struct Decoders {
    zrle: Inflater,
    zlib: Inflater,
    cursors: apple::CursorCache,
}

/// Read updates until the connection ends. `on_change` runs after each complete update.
pub async fn read_loop<S: AsyncRead + Unpin>(
    s: &mut S,
    screen: &SharedScreen,
    input: &UnboundedSender<Input>,
    use_apple: bool,
    mut on_change: impl FnMut(),
    mut on_cut_text: impl FnMut(String),
) -> Result<()> {
    let mut decoders = Decoders::default();
    let mut chose_display = false;
    loop {
        match s.read_u8().await? {
            0 => {
                s.read_u8().await?;
                let count = s.read_u16().await?;
                let mut resized = false;
                let mut layout = None;
                let mut pixels = false;
                for _ in 0..count {
                    match read_rect(s, screen, &mut decoders, use_apple).await? {
                        Effect::Pixels => pixels = true,
                        Effect::Resized => resized = true,
                        Effect::Layout(l) => layout = Some(l),
                        Effect::Last => break,
                        Effect::Other => {}
                    }
                }
                let (w, h) = {
                    let mut g = screen.lock().unwrap();
                    g.has_picture |= pixels;
                    g.stats.updates += pixels as u64;
                    (g.fb.w as u16, g.fb.h as u16)
                };
                if let Some(l) = layout {
                    // A Mac starts by showing every display at once. Begin with the main one.
                    let first = !std::mem::replace(&mut chose_display, true);
                    let main = l.displays.iter().find(|d| d.main).or(l.displays.first());
                    let switch = main.filter(|_| first && l.current.is_none() && l.displays.len() > 1);
                    if let Some(d) = switch {
                        let _ = input.send(Input::Apple(apple::show_display(Some(d.id))));
                    }
                    // Every new layout stops the pushed updates until we ask again.
                    let _ = input.send(Input::Apple(apple::push_updates(w, h)));
                    if switch.is_none() {
                        let _ = input.send(Input::Refresh { full: true, w, h });
                    }
                } else if !use_apple {
                    let _ = input.send(Input::Refresh { full: resized, w, h });
                }
                on_change();
            }
            1 => {
                // A colour table. It doesn't apply to our pixel format, so skip it.
                s.read_exact(&mut [0u8; 3]).await?;
                let n = s.read_u16().await? as usize;
                s.read_exact(&mut vec![0; n * 6]).await?;
            }
            2 => {} // Bell
            3 => {
                s.read_exact(&mut [0u8; 3]).await?;
                let text = read_block(s, MAX_CLIPBOARD).await?;
                on_cut_text(text.iter().map(|&b| b as char).collect());
            }
            // Status notes, such as "the clipboard changed" and a heartbeat.
            0x14 if use_apple => {
                s.read_u8().await?;
                let len = s.read_u16().await?;
                skip(s, len as u64).await?;
            }
            // A file being dragged on the Mac, which we can't receive.
            0x20 if use_apple => {
                let mut head = [0u8; 15];
                s.read_exact(&mut head).await?;
                let len = u32::from_be_bytes(head[11..15].try_into().unwrap());
                ensure!(len < 100 << 20, "The Mac sent more data than expected.");
                skip(s, len as u64).await?;
            }
            0x23 if use_apple => {
                let mut head = [0u8; 17];
                s.read_exact(&mut head).await?;
                skip(s, u16::from_be_bytes([head[1], head[2]]).saturating_sub(14) as u64).await?;
            }
            other => bail!("The Mac sent a message this app doesn't understand (type {other})."),
        }
    }
}

async fn skip<S: AsyncRead + Unpin>(s: &mut S, len: u64) -> Result<()> {
    let n = tokio::io::copy(&mut s.take(len), &mut tokio::io::sink()).await?;
    ensure!(n == len, "The connection to the Mac ended.");
    Ok(())
}

async fn read_rect<S: AsyncRead + Unpin>(
    s: &mut S,
    screen: &SharedScreen,
    d: &mut Decoders,
    use_apple: bool,
) -> Result<Effect> {
    let x = s.read_u16().await? as usize;
    let y = s.read_u16().await? as usize;
    let w = s.read_u16().await? as usize;
    let h = s.read_u16().await? as usize;
    let encoding = s.read_i32().await?;
    let r = Rect { x, y, w, h };

    match encoding {
        ENC_DESKTOP_SIZE => {
            // In Apple's mode, the display list has the final word on size.
            if use_apple {
                return Ok(Effect::Other);
            }
            screen.lock().unwrap().fb.resize(w, h)?;
            return Ok(Effect::Resized);
        }
        ENC_LAST_RECT => return Ok(Effect::Last),
        apple::ENC_POINTER_POSITION if use_apple => return Ok(Effect::Other),
        apple::ENC_VENDOR_KEYS | apple::ENC_KEYBOARD if use_apple => {
            let len = s.read_u16().await?;
            skip(s, len as u64).await?;
            return Ok(Effect::Other);
        }
        apple::ENC_DISPLAY_INFO if use_apple => {
            let mut head = [0u8; 10];
            s.read_exact(&mut head).await?;
            skip(s, u16::from_be_bytes([head[8], head[9]]) as u64 * 0x1c).await?;
            return Ok(Effect::Other);
        }
        apple::ENC_LAYOUT if use_apple => {
            let mut body = vec![0; s.read_u16().await? as usize];
            s.read_exact(&mut body).await?;
            let layout = apple::parse_layout(&body)?;
            let mut g = screen.lock().unwrap();
            g.fb.resize(layout.picture.0 as usize, layout.picture.1 as usize)?;
            g.layout = Some(layout.clone());
            return Ok(Effect::Layout(layout));
        }
        apple::ENC_CURSOR if use_apple => {
            let id = s.read_u32().await?;
            let packed = read_block(s, 8 << 20).await?;
            // A pointer we can't read isn't worth ending the session for.
            if let Ok(Some(shape)) = d.cursors.accept(id, (x, y), (w, h), &packed) {
                let mut g = screen.lock().unwrap();
                g.cursor = shape;
                g.cursor_version += 1;
            }
            return Ok(Effect::Other);
        }
        ENC_CURSOR => {
            ensure!(w <= MAX_SIDE / 16 && h <= MAX_SIDE / 16, "The Mac sent an oversized pointer.");
            let mut data = vec![0; w * h * 4];
            let mut mask = vec![0; w.div_ceil(8) * h];
            s.read_exact(&mut data).await?;
            s.read_exact(&mut mask).await?;
            let mut g = screen.lock().unwrap();
            g.cursor = Cursor { w, h, hot_x: x, hot_y: y, pixels: cursor_pixels(w, &data, &mask) };
            g.cursor_version += 1;
            return Ok(Effect::Other);
        }
        _ => {}
    }

    screen.lock().unwrap().fb.check(r)?;
    let plain = w * h * 4;
    let mut bytes = plain;
    let mut decoding = Duration::ZERO;
    match encoding {
        ENC_RAW => {
            let mut data = vec![0; plain];
            s.read_exact(&mut data).await?;
            screen.lock().unwrap().fb.raw(r, &data)?;
        }
        ENC_COPY => {
            let (fx, fy) = (s.read_u16().await? as usize, s.read_u16().await? as usize);
            screen.lock().unwrap().fb.copy(r, fx, fy)?;
        }
        ENC_ZLIB => {
            let packed = read_block(s, plain * 2 + 4096).await?;
            bytes = packed.len();
            let start = Instant::now();
            let data = d.zlib.inflate(&packed, plain)?;
            screen.lock().unwrap().fb.raw(r, &data)?;
            decoding = start.elapsed();
        }
        ENC_ZRLE => {
            let packed = read_block(s, plain * 2 + 4096).await?;
            bytes = packed.len();
            let start = Instant::now();
            // Worst case per tile: a kind byte, a palette, and run lengths for each pixel.
            let tiles = w.div_ceil(64) * h.div_ceil(64);
            let data = d.zrle.inflate(&packed, plain + tiles * 400)?;
            screen.lock().unwrap().fb.zrle(r, &data)?;
            decoding = start.elapsed();
        }
        other => bail!("The Mac used a screen format this app doesn't support ({other})."),
    }
    let mut g = screen.lock().unwrap();
    g.stats.bytes += bytes as u64;
    g.stats.decoding += decoding;
    Ok(Effect::Pixels)
}

fn cursor_pixels(w: usize, data: &[u8], mask: &[u8]) -> Vec<Rgba> {
    let stride = w.div_ceil(8);
    data.chunks_exact(4)
        .enumerate()
        .map(|(i, p)| {
            let (col, row) = (i % w, i / w);
            let visible = mask[row * stride + col / 8] >> (7 - col % 8) & 1 == 1;
            if visible { [p[2], p[1], p[0], 255] } else { [0; 4] }
        })
        .collect()
}

/// Send clicks and keys at once, and mouse movement at a steady pace.
pub async fn write_loop<S: AsyncWrite + Unpin>(
    s: &mut S,
    input: &mut UnboundedReceiver<Input>,
) -> Result<()> {
    let mut last_move = tokio::time::Instant::now() - MOVE_INTERVAL;
    while let Some(first) = input.recv().await {
        let mut batch = vec![first];
        loop {
            while let Ok(next) = input.try_recv() {
                push_coalesced(&mut batch, next);
            }
            // Movement can wait a few milliseconds for company. Anything else goes now.
            let can_wait = batch.iter().all(|i| {
                matches!(i, Input::Scroll { .. })
                    || matches!((i, &batch[0]), (Input::Pointer { buttons: a, .. }, Input::Pointer { buttons: b, .. }) if a == b)
            });
            if !can_wait {
                break;
            }
            match tokio::time::timeout_at(last_move + MOVE_INTERVAL, input.recv()).await {
                Ok(Some(next)) => push_coalesced(&mut batch, next),
                Ok(None) | Err(_) => break,
            }
        }
        last_move = tokio::time::Instant::now();
        let mut out = Vec::new();
        batch.iter().for_each(|i| encode(i, &mut out));
        s.write_all(&out).await?;
        s.flush().await?;
    }
    Ok(())
}

/// Skip intermediate mouse positions, but never a click.
fn push_coalesced(batch: &mut Vec<Input>, next: Input) {
    let n = batch.len();
    if let (Some(Input::Scroll { dx, dy, x, y }), Input::Scroll { dx: dx2, dy: dy2, x: x2, y: y2 }) =
        (batch.last_mut(), &next)
    {
        (*dx, *dy, *x, *y) = (*dx + dx2, *dy + dy2, *x2, *y2);
        return;
    }
    if let Input::Pointer { buttons: new, .. } = next {
        if n >= 2 {
            if let [Input::Pointer { buttons: a, .. }, Input::Pointer { buttons: b, .. }] =
                batch[n - 2..]
            {
                if a == b && b == new {
                    batch[n - 1] = next;
                    return;
                }
            }
        }
    }
    batch.push(next);
}

fn encode(input: &Input, out: &mut Vec<u8>) {
    match input {
        Input::Key { keysym, down } => {
            out.extend([4, *down as u8, 0, 0]);
            out.extend(keysym.to_be_bytes());
        }
        Input::Pointer { x, y, buttons } => {
            out.extend([5, *buttons]);
            out.extend(x.to_be_bytes());
            out.extend(y.to_be_bytes());
        }
        Input::CutText(text) => {
            // This message only carries Latin-1.
            let bytes: Vec<u8> =
                text.chars().map(|c| u8::try_from(c as u32).unwrap_or(b'?')).collect();
            out.extend([6, 0, 0, 0]);
            out.extend((bytes.len() as u32).to_be_bytes());
            out.extend(bytes);
        }
        Input::Scroll { dx, dy, x, y } => out.extend(apple::scroll(*dx, *dy, *x, *y)),
        Input::Apple(message) => out.extend(message),
        Input::Refresh { full, w, h } => {
            out.extend([3, !*full as u8, 0, 0, 0, 0]);
            out.extend(w.to_be_bytes());
            out.extend(h.to_be_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn login<'a>(username: &'a str, vnc: Option<&'a str>) -> Login<'a> {
        Login { username, password: "secret", vnc_password: vnc }
    }

    #[test]
    fn security_choice() {
        let mac = [30, 33, 36, 35];
        let mac_with_vnc = [30, 33, 36, 35, 2];
        assert_eq!(choose_security(&mac, &login("g", None)).unwrap(), 30);
        assert_eq!(choose_security(&mac_with_vnc, &login("g", None)).unwrap(), 30);
        assert_eq!(choose_security(&mac_with_vnc, &login("g", Some("x"))).unwrap(), 2);
        assert!(choose_security(&mac, &login("g", Some("x"))).is_err());
        assert!(choose_security(&mac, &login("", None)).is_err());
    }

    #[test]
    fn the_account_password_is_never_used_for_the_weak_scheme() {
        assert!(choose_security(&[2], &login("g", None)).is_err());
    }

    #[test]
    fn moves_are_joined_but_clicks_survive() {
        let p = |x, buttons| Input::Pointer { x, y: 0, buttons };
        let mut batch = vec![p(0, 0)];
        for i in [p(1, 0), p(2, 0), p(3, 0), p(3, 1), p(3, 0), p(4, 0), p(5, 0)] {
            push_coalesced(&mut batch, i);
        }
        assert_eq!(batch, vec![p(0, 0), p(3, 0), p(3, 1), p(3, 0), p(5, 0)]);
    }

    #[test]
    fn scrolls_add_up() {
        let mut batch = vec![Input::Scroll { dx: 0, dy: 5, x: 1, y: 1 }];
        push_coalesced(&mut batch, Input::Scroll { dx: 1, dy: -2, x: 3, y: 4 });
        assert_eq!(batch, [Input::Scroll { dx: 1, dy: 3, x: 3, y: 4 }]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_click_is_not_held_back_by_movement() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (mut here, mut there) = tokio::io::duplex(1024);
        tokio::spawn(async move { write_loop(&mut here, &mut rx).await });
        let p = |x, buttons| Input::Pointer { x, y: 0, buttons };
        let mut got = [0u8; 6];
        tx.send(p(1, 0)).unwrap();
        there.read_exact(&mut got).await.unwrap();
        let start = tokio::time::Instant::now();
        for i in [p(2, 0), p(3, 0), p(3, 1)] {
            tx.send(i).unwrap();
        }
        let mut got = [0u8; 18];
        there.read_exact(&mut got).await.unwrap();
        assert_eq!((got[13], start.elapsed()), (1, Duration::ZERO));
    }

    #[test]
    fn messages_have_the_documented_layout() {
        let bytes = |i| {
            let mut v = vec![];
            encode(&i, &mut v);
            v
        };
        assert_eq!(bytes(Input::Key { keysym: 0xffe9, down: true }), [4, 1, 0, 0, 0, 0, 0xff, 0xe9]);
        assert_eq!(bytes(Input::Pointer { x: 258, y: 3, buttons: 1 }), [5, 1, 1, 2, 0, 3]);
        assert_eq!(
            bytes(Input::Refresh { full: false, w: 256, h: 2 }),
            [3, 1, 0, 0, 0, 0, 1, 0, 0, 2]
        );
        assert_eq!(bytes(Input::CutText("ñ✓".into())), [6, 0, 0, 0, 0, 0, 0, 2, 0xf1, b'?']);
    }
}
