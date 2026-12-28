//! Checks decoding against a real VNC server. Needs one without a password, so it's opt-in:
//! `VNC_PORT=5907 VNC_DUMP=out.ppm cargo test --test live -- --ignored`

use mac_viewer::rfb::{handshake, read_loop, Login, SharedScreen};
use std::time::Duration;

#[tokio::test]
#[ignore]
async fn dumps_the_screen() {
    let port: u16 = std::env::var("VNC_PORT").unwrap().parse().unwrap();
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let screen = SharedScreen::default();
    let login = Login { username: "", password: "", vnc_password: None };
    handshake(&mut s, login, &screen, false).await.unwrap();
    let (mut r, mut w) = s.into_split();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::select! {
        e = read_loop(&mut r, &screen, &tx, false, || {}, |_| {}) => panic!("{e:?}"),
        e = mac_viewer::rfb::write_loop(&mut w, &mut rx) => panic!("{e:?}"),
        _ = tokio::time::sleep(Duration::from_secs(5)) => {}
    }
    let g = screen.lock().unwrap();
    let mut out = format!("P6 {} {} 255\n", g.fb.w, g.fb.h).into_bytes();
    out.extend(g.fb.pixels.iter().flat_map(|p| [p[0], p[1], p[2]]));
    std::fs::write(std::env::var("VNC_DUMP").unwrap(), out).unwrap();
}
