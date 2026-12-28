//! Takes keyboard and wheel events before the interface sees them, so that shortcuts such as
//! Ctrl+C or Ctrl+Plus reach the Mac instead of this app. Input goes straight to the connection
//! from here, without waiting for the window to redraw.

use eframe::egui;
use mac_viewer::keys::{KeyMapper, Press};
use mac_viewer::rfb::Input;
use tokio::sync::mpsc::UnboundedSender;
use winit::application::ApplicationHandler;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, StartCause, WindowEvent};
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::{Key, NamedKey};
use winit::window::WindowId;

pub enum Action {
    ToggleFullscreen,
    ToggleCtrlIsCommand,
    /// Something was probably just copied on the Mac.
    Copied,
    FocusGained,
    FocusLost,
}

/// Where the Mac's screen is in the window, in physical pixels, and how to talk about it.
#[derive(Clone, Copy, Default)]
pub struct Target {
    pub min: (f64, f64),
    pub size: (f64, f64),
    /// The range of positions the Mac expects.
    pub remote: (f64, f64),
    /// Apple's mode numbers the right and middle buttons the other way round.
    pub apple: bool,
    /// The Mac accepts smooth scrolling.
    pub smooth_scroll: bool,
}

#[derive(Default)]
pub struct Router {
    pub target: Option<Target>,
    pub link: Option<UnboundedSender<Input>>,
    pub scroll_speed: u8,
    /// Mouse buttons held, as the Mac numbers them.
    buttons: u8,
    pointer: (u16, u16),
    /// The mouse is over the Mac's screen.
    inside: bool,
    /// Scrolling too small to send yet.
    leftover: (f64, f64),

    /// True while the Mac's screen should receive the keyboard.
    pub capture: bool,
    pub keys: KeyMapper,
    pub actions: Vec<Action>,
    pub ctx: Option<egui::Context>,
}

impl Router {
    fn send(&self, input: Input) {
        if let Some(link) = &self.link {
            let _ = link.send(input);
        }
    }

    fn release_all(&mut self) {
        for (keysym, down) in self.keys.release_all() {
            self.send(Input::Key { keysym, down });
        }
        if self.buttons != 0 {
            self.buttons = 0;
            self.send_pointer(0);
        }
    }

    fn send_pointer(&self, buttons: u8) {
        let (x, y) = self.pointer;
        self.send(Input::Pointer { x, y, buttons });
    }

    /// Returns true when the movement was only the Mac's business.
    fn mouse_moved(&mut self, x: f64, y: f64) -> bool {
        let Some(t) = self.target else { return false };
        let (rx, ry) = ((x - t.min.0) / t.size.0, (y - t.min.1) / t.size.1);
        let was_inside = self.inside;
        self.inside = (0.0..1.0).contains(&rx) && (0.0..1.0).contains(&ry);
        if !self.inside && self.buttons == 0 {
            return false;
        }
        let to = |v: f64, max: f64| (v * max).clamp(0.0, max - 1.0) as u16;
        self.pointer = (to(rx, t.remote.0), to(ry, t.remote.1));
        self.send_pointer(self.buttons);
        // Let the interface see the mouse arrive, so it can update what it was hovering.
        was_inside && self.inside
    }

    fn mouse_button(&mut self, button: MouseButton, pressed: bool) -> bool {
        let apple = self.target.is_some_and(|t| t.apple);
        let bit = match (button, apple) {
            (MouseButton::Left, _) => 1,
            (MouseButton::Right, true) | (MouseButton::Middle, false) => 2,
            (MouseButton::Middle, true) | (MouseButton::Right, false) => 4,
            _ => return false,
        };
        // Only start a click on the Mac's screen, but always finish one.
        if pressed && !self.inside || !pressed && self.buttons & bit == 0 {
            return false;
        }
        if pressed { self.buttons |= bit } else { self.buttons &= !bit }
        self.send_pointer(self.buttons);
        true
    }

    /// Wheel notches. Right and down are positive.
    fn scroll(&mut self, x: f64, y: f64) {
        let Some(t) = self.target else { return };
        let speed = self.scroll_speed as f64;
        if t.smooth_scroll {
            const POINTS_PER_NOTCH: f64 = 20.0;
            self.leftover.0 += x * speed * POINTS_PER_NOTCH;
            self.leftover.1 += y * speed * POINTS_PER_NOTCH;
            let (dx, dy) = (self.leftover.0.trunc(), self.leftover.1.trunc());
            self.leftover = (self.leftover.0 - dx, self.leftover.1 - dy);
            if (dx, dy) != (0.0, 0.0) {
                let (x, y) = self.pointer;
                self.send(Input::Scroll { dx: dx as i32, dy: dy as i32, x, y });
            }
            return;
        }
        // Basic VNC has no wheel message: each step is a click of button 4 to 7.
        self.leftover.0 += x * speed;
        self.leftover.1 += y * speed;
        for (left, negative, positive) in
            [(self.leftover.1, 8u8, 16u8), (self.leftover.0, 32, 64)]
        {
            let bit = if left < 0.0 { negative } else { positive };
            for _ in 0..left.abs().min(60.0) as u32 {
                self.send_pointer(self.buttons | bit);
                self.send_pointer(self.buttons);
            }
        }
        self.leftover = (self.leftover.0.fract(), self.leftover.1.fract());
    }

    /// Switch capture on or off, letting go of held keys when it ends.
    pub fn set_capture(&mut self, on: bool) {
        if self.capture && !on {
            self.release_all();
        }
        self.capture = on;
    }

    /// Returns true when the event was used and the interface shouldn't see it.
    fn handle(&mut self, event: &WindowEvent) -> bool {
        match event {
            WindowEvent::Focused(true) => {
                self.actions.push(Action::FocusGained);
                false
            }
            WindowEvent::Focused(false) => {
                self.release_all();
                self.actions.push(Action::FocusLost);
                false
            }
            _ if !self.capture => false,
            // Otherwise the interface would treat Ctrl plus the wheel as a zoom.
            WindowEvent::ModifiersChanged(_) => true,
            WindowEvent::KeyboardInput { event, is_synthetic, .. } => {
                let pressed = event.state == ElementState::Pressed;
                if *is_synthetic && pressed {
                    return true;
                }
                match event.logical_key {
                    Key::Named(NamedKey::F11) => {
                        if pressed && !event.repeat {
                            self.actions.push(Action::ToggleFullscreen);
                        }
                    }
                    Key::Named(NamedKey::F12) => {
                        if pressed && !event.repeat {
                            self.actions.push(Action::ToggleCtrlIsCommand);
                        }
                    }
                    _ => {
                        let copy = pressed
                            && self.keys.command_held()
                            && matches!(&event.logical_key,
                                Key::Character(c) if c.eq_ignore_ascii_case("c") || c.eq_ignore_ascii_case("x"));
                        let mapped = self.keys.map(Press {
                            physical: event.physical_key,
                            logical: &event.logical_key,
                            text: event.text.as_deref(),
                            location: event.location,
                            state: event.state,
                        });
                        for (keysym, down) in mapped {
                            self.send(Input::Key { keysym, down });
                        }
                        if copy {
                            self.actions.push(Action::Copied);
                        }
                    }
                }
                true
            }
            WindowEvent::MouseWheel { delta, .. } if self.inside => {
                let (x, y) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (*x as f64, *y as f64),
                    MouseScrollDelta::PixelDelta(p) => (p.x / 40.0, p.y / 40.0),
                };
                self.scroll(-x, -y);
                true
            }
            WindowEvent::CursorMoved { position, .. } => self.mouse_moved(position.x, position.y),
            WindowEvent::MouseInput { state, button, .. } => {
                self.mouse_button(*button, *state == ElementState::Pressed)
            }
            _ => false,
        }
    }
}

pub struct Shell<'a> {
    pub inner: eframe::EframeWinitApplication<'a>,
    pub router: std::sync::Arc<std::sync::Mutex<Router>>,
}

impl ApplicationHandler<eframe::UserEvent> for Shell<'_> {
    fn window_event(&mut self, el: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let (used, ctx) = {
            let mut r = self.router.lock().unwrap();
            let used = r.handle(&event);
            (used, r.ctx.clone().filter(|_| !r.actions.is_empty()))
        };
        if let Some(ctx) = ctx {
            ctx.request_repaint();
        }
        if !used {
            self.inner.window_event(el, id, event);
        }
    }

    fn resumed(&mut self, el: &ActiveEventLoop) {
        self.inner.resumed(el);
    }
    fn suspended(&mut self, el: &ActiveEventLoop) {
        self.inner.suspended(el);
    }
    fn new_events(&mut self, el: &ActiveEventLoop, cause: StartCause) {
        self.inner.new_events(el, cause);
    }
    fn user_event(&mut self, el: &ActiveEventLoop, event: eframe::UserEvent) {
        self.inner.user_event(el, event);
    }
    fn device_event(
        &mut self,
        el: &ActiveEventLoop,
        id: winit::event::DeviceId,
        event: winit::event::DeviceEvent,
    ) {
        self.inner.device_event(el, id, event);
    }
    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        self.inner.about_to_wait(el);
    }
    fn exiting(&mut self, el: &ActiveEventLoop) {
        self.inner.exiting(el);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn router(apple: bool) -> (Router, tokio::sync::mpsc::UnboundedReceiver<Input>) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let target = Target {
            min: (100.0, 50.0),
            size: (1512.0, 982.0),
            remote: (3024.0, 1964.0),
            apple,
            smooth_scroll: apple,
        };
        let r = Router { link: Some(tx), target: Some(target), scroll_speed: 3, ..Default::default() };
        (r, rx)
    }

    #[test]
    fn positions_use_the_macs_full_resolution() {
        let (mut r, mut rx) = router(true);
        assert!(!r.mouse_moved(856.0, 541.0), "the interface sees the mouse arrive");
        assert!(r.mouse_moved(100.0, 50.0));
        assert!(!r.mouse_moved(10.0, 10.0));
        assert_eq!(rx.try_recv().unwrap(), Input::Pointer { x: 1512, y: 982, buttons: 0 });
        assert_eq!(rx.try_recv().unwrap(), Input::Pointer { x: 0, y: 0, buttons: 0 });
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn right_click_uses_the_number_each_mode_expects() {
        for (apple, bit) in [(true, 2), (false, 4)] {
            let (mut r, mut rx) = router(apple);
            r.mouse_moved(100.0, 50.0);
            r.mouse_button(MouseButton::Right, true);
            rx.try_recv().unwrap();
            assert_eq!(rx.try_recv().unwrap(), Input::Pointer { x: 0, y: 0, buttons: bit });
        }
    }

    #[test]
    fn dragging_off_the_screen_still_ends() {
        let (mut r, mut rx) = router(true);
        r.mouse_moved(200.0, 100.0);
        r.mouse_button(MouseButton::Left, true);
        r.mouse_moved(-500.0, 100.0);
        assert!(r.mouse_button(MouseButton::Left, false));
        let last = std::iter::from_fn(|| rx.try_recv().ok()).last().unwrap();
        assert_eq!(last, Input::Pointer { x: 0, y: 100, buttons: 0 });
        assert!(!r.mouse_button(MouseButton::Left, true), "outside, so not ours");
    }

    #[test]
    fn scrolling_smooth_and_basic() {
        let (mut r, mut rx) = router(true);
        r.scroll(0.0, 1.0);
        assert_eq!(rx.try_recv().unwrap(), Input::Scroll { dx: 0, dy: 60, x: 0, y: 0 });
        let (mut r, mut rx) = router(false);
        r.scroll(0.0, -1.0);
        let sent: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert_eq!(sent.len(), 6);
        assert_eq!(sent[0], Input::Pointer { x: 0, y: 0, buttons: 8 });
    }
}
