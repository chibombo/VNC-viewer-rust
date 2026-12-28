# Mac Viewer

A small personal VNC viewer for Windows, written in Rust, for controlling a Mac through its built-in Screen Sharing.

## Set up the Mac (once)

In **System Settings > General > Sharing**:

1. Turn on **Screen Sharing**, and allow your user under the info button.
2. Turn on **Remote Login**, and allow your user there too. This is what encrypts the session.

Keep the Mac awake and plugged in. Its address is shown under Screen Sharing's info button.

## Keys

| On Windows | On the Mac |
|---|---|
| Left Ctrl | Command (F12 switches it back to Control, for Terminal) |
| Right Ctrl | Control |
| Alt | Option |
| Windows key | Control, or Command when F12 mode is off |
| F11 | Full screen on or off (not sent to the Mac) |

Windows keeps some shortcuts, such as Alt+Tab, for itself. Use **Send keys** for the Mac versions.

## Speed and picture

- **Fast mode** speaks Apple's own version of VNC. The Mac pushes changes as they happen, draws at the size of your window, and sends its pointer separately. If a Mac doesn't support it, the app uses basic VNC instead. You can turn it off under **Advanced**. Apple doesn't document this mode, so a macOS update could break it.
- **View > Match the Mac's colors** converts the Mac's wide-gamut colors for a standard monitor.
- **View > Show performance** shows delay, updates per second, data used and which mode is active.
- **View** also lets you pick a display when the Mac has more than one.

## Security

- With encryption on, everything goes through SSH. The Mac's identity is checked on every connection, and the app stops before sending your password if it changes.
- With encryption off, Apple's login still protects the password, but the picture and your typing are not encrypted.
- Passwords are never saved. Settings live in `%APPDATA%\mac-viewer\config.json`.
- Away from home, use a VPN such as Tailscale. Don't open ports 22 or 5900 on your router.

## Not included

Sound, file transfer, and copying anything other than text.

## Build it

Install Rust from <https://rustup.rs> (on Windows, include the Visual Studio C++ build tools it offers), then:

```
cargo test
cargo build --release
```

The app is `target\release\mac-viewer.exe`.

## Where things are

| File | What it does |
|---|---|
| `src/rfb.rs` | The VNC protocol |
| `src/apple.rs` | Apple's faster version of it |
| `src/color.rs` | Color conversion |
| `src/auth.rs` | Apple's login and the classic VNC password |
| `src/decode.rs` | Turns updates into a picture |
| `src/ssh.rs` | Encryption and clipboard sharing |
| `src/session.rs` | Runs one connection in the background |
| `src/keys.rs` | Keyboard mapping. Change shortcuts here |
| `src/input.rs`, `src/app.rs`, `src/main.rs` | The window |
| `tests/tools/` | Stand-in Macs for testing: `fake_mac.py` is basic, `fast_mac.py` speaks Apple's version |

## License

[MIT + NO CLAUDE (MITNC-1.0)](LICENSE). This is a source-available license, not an OSI open source one.

Parts of `src/apple.rs` are based on MIT-licensed code; see [THIRD-PARTY.md](THIRD-PARTY.md).
