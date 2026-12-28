// Don't open a console window alongside the app on Windows.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod app;
mod input;

use eframe::egui;
use std::sync::{Arc, Mutex};
use winit::event_loop::{ControlFlow, EventLoop};

fn main() {
    if let Err(e) = run() {
        // Nothing to draw into, so leave a note where the user can find it.
        let note = std::env::temp_dir().join("mac-viewer-error.txt");
        let _ = std::fs::write(note, format!("Mac Viewer couldn't start: {e}\n"));
        eprintln!("Mac Viewer couldn't start: {e}");
        std::process::exit(1);
    }
}

fn run() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Mac Viewer")
            .with_inner_size([1100.0, 740.0])
            .with_min_inner_size([420.0, 480.0]),
        renderer: eframe::Renderer::Glow,
        // Show each update at once. Windows already prevents tearing for windowed apps.
        glow_options: eframe::egui_glow::GlowConfiguration { vsync: false, ..Default::default() },
        ..Default::default()
    };
    let event_loop = EventLoop::<eframe::UserEvent>::with_user_event().build()?;
    event_loop.set_control_flow(ControlFlow::Wait);

    let router = Arc::new(Mutex::new(input::Router::default()));
    let inner = eframe::create_native(
        "Mac Viewer",
        options,
        Box::new({
            let router = router.clone();
            move |cc| Ok(Box::new(app::App::new(cc, router)))
        }),
        &event_loop,
    );
    event_loop.run_app(&mut input::Shell { inner, router })?;
    Ok(())
}
