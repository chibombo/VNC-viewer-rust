//! One connection to the Mac, running in the background.

use crate::apple::ServerInfo;
use crate::rfb::{self, Input, Login, LoginRefused, SharedScreen};
use crate::ssh::{self, HostKeyQuestion};
use anyhow::{Context, Result};
use std::sync::{mpsc, Arc};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use zeroize::Zeroizing;

pub struct Params {
    pub host: String,
    pub username: String,
    pub password: Zeroizing<String>,
    pub vnc_password: Option<Zeroizing<String>>,
    pub vnc_port: u16,
    pub ssh: Option<SshParams>,
    /// Try Apple's faster version of the protocol first.
    pub fast_mode: bool,
}

pub struct SshParams {
    pub port: u16,
    /// The identity approved earlier, if any.
    pub known: Option<String>,
}

pub enum Event {
    Status(&'static str),
    HostKey(HostKeyQuestion),
    Connected { name: String, apple: Option<ServerInfo> },
    Clipboard(String),
    Ended(String),
}

enum Clip {
    Push(String),
    Pull { delay: Duration },
}

pub struct Session {
    pub events: mpsc::Receiver<Event>,
    pub screen: SharedScreen,
    input: UnboundedSender<Input>,
    clip: UnboundedSender<Clip>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.task.abort();
    }
}

type Notify = Arc<dyn Fn() + Send + Sync>;

impl Session {
    /// `notify` wakes the window up when there is something new to show.
    pub fn start(rt: &tokio::runtime::Runtime, params: Params, notify: Notify) -> Self {
        let (event_tx, events) = mpsc::channel();
        let (input, input_rx) = unbounded_channel();
        let (clip, clip_rx) = unbounded_channel();
        let screen = SharedScreen::default();
        let emit = Emit { tx: event_tx, notify };
        let task = rt.spawn({
            let (screen, input) = (screen.clone(), input.clone());
            async move {
                let Err(e) = run(params, screen, input, input_rx, clip_rx, emit.clone()).await;
                emit.send(Event::Ended(describe(&e)));
            }
        });
        Self { events, screen, input, clip, task }
    }

    /// A direct line for input, so it needn't wait for the window to redraw.
    pub fn input(&self) -> UnboundedSender<Input> {
        self.input.clone()
    }

    pub fn send(&self, input: Input) {
        let _ = self.input.send(input);
    }

    pub fn push_clipboard(&self, text: String) {
        let _ = self.clip.send(Clip::Push(text));
    }

    /// Fetch the Mac's clipboard, after giving it a moment to finish copying.
    pub fn pull_clipboard(&self, delay: Duration) {
        let _ = self.clip.send(Clip::Pull { delay });
    }
}

#[derive(Clone)]
struct Emit {
    tx: mpsc::Sender<Event>,
    notify: Notify,
}

impl Emit {
    fn send(&self, e: Event) {
        let _ = self.tx.send(e);
        (self.notify)();
    }
}

/// Our own messages already say everything useful; only add the cause when it helps.
fn describe(e: &anyhow::Error) -> String {
    if let Some(io) = e.downcast_ref::<std::io::Error>() {
        if io.kind() == std::io::ErrorKind::UnexpectedEof {
            return "The connection to the Mac ended.".into();
        }
        return format!("The connection to the Mac was lost ({io}).");
    }
    let cause = e.root_cause().to_string();
    let top = e.to_string();
    if cause == top { top } else { format!("{top}\n\nDetails: {cause}") }
}

pub async fn dial(host: &str, port: u16) -> Result<TcpStream> {
    let stream = tokio::time::timeout(Duration::from_secs(10), TcpStream::connect((host, port)))
        .await
        .context("No answer after 10 seconds.")??;
    stream.set_nodelay(true)?;
    Ok(stream)
}

async fn run(
    p: Params,
    screen: SharedScreen,
    input: UnboundedSender<Input>,
    input_rx: UnboundedReceiver<Input>,
    clip_rx: UnboundedReceiver<Clip>,
    emit: Emit,
) -> Result<std::convert::Infallible> {
    emit.send(Event::Status("Reaching your Mac…"));
    let ssh = match &p.ssh {
        None => None,
        Some(params) => {
            let ask = {
                let emit = emit.clone();
                Box::new(move |q| emit.send(Event::HostKey(q)))
            };
            let known = params.known.clone();
            Some(ssh::connect(&p.host, params.port, &p.username, &p.password, known, ask).await?)
        }
    };
    let mut link = Link { p: &p, screen, input, input_rx, clip_rx, ssh, emit };
    if p.fast_mode {
        let error = match link.open_and_view(true).await {
            Ok(never) => match never {},
            Err(e) => e,
        };
        let started = link.screen.lock().unwrap().has_picture;
        if started || error.is::<LoginRefused>() || error.is::<Unreachable>() {
            return Err(error);
        }
        // This Mac may not support the fast mode, so quietly use the basic one.
        link.emit.send(Event::Status("Trying the basic mode…"));
        *link.screen.lock().unwrap() = Default::default();
        while link.input_rx.try_recv().is_ok() {}
    }
    link.open_and_view(false).await
}

/// We never got as far as talking to Screen Sharing.
#[derive(Debug)]
struct Unreachable(String);

impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Unreachable {}

struct Link<'a> {
    p: &'a Params,
    screen: SharedScreen,
    input: UnboundedSender<Input>,
    input_rx: UnboundedReceiver<Input>,
    clip_rx: UnboundedReceiver<Clip>,
    ssh: Option<ssh::Session>,
    emit: Emit,
}

impl Link<'_> {
    async fn open_and_view(&mut self, fast: bool) -> Result<std::convert::Infallible> {
        self.emit.send(Event::Status("Opening Screen Sharing…"));
        match self.ssh.clone() {
            Some(s) => {
                let stream = ssh::open_screen_sharing(&s, self.p.vnc_port)
                    .await
                    .map_err(|e| Unreachable(describe(&e)))?;
                self.view(stream, fast).await
            }
            None => {
                let stream = dial(&self.p.host, self.p.vnc_port).await.map_err(|e| {
                    Unreachable(format!(
                        "Couldn't reach {}. Check that the Mac is awake, on the same network, and \
                         that Screen Sharing is on.\n\nDetails: {e}",
                        self.p.host
                    ))
                })?;
                self.view(stream, fast).await
            }
        }
    }

    async fn view<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        mut stream: S,
        fast: bool,
    ) -> Result<std::convert::Infallible> {
        let login = Login {
            username: &self.p.username,
            password: &self.p.password,
            vnc_password: self.p.vnc_password.as_ref().map(|s| s.as_str()),
        };
        let greeting = tokio::time::timeout(
            Duration::from_secs(30),
            rfb::handshake(&mut stream, login, &self.screen, fast),
        )
        .await
        .context("Screen Sharing didn't answer in time.")??;
        let use_apple = greeting.apple.is_some();

        let (mut read, mut write) = tokio::io::split(stream);
        // Big updates arrive in one go, but the many small header reads benefit from a buffer.
        let mut read = tokio::io::BufReader::with_capacity(256 * 1024, &mut read);
        let over_ssh = self.ssh.is_some();
        let (screen, emit, input) = (&self.screen, &self.emit, &self.input);
        let reader = rfb::read_loop(
            &mut read,
            screen,
            input,
            use_apple,
            || (emit.notify)(),
            |text| {
                if !over_ssh {
                    emit.send(Event::Clipboard(text));
                }
            },
        );
        let writer = rfb::write_loop(&mut write, &mut self.input_rx);
        let clipboard = clipboard_loop(&mut self.clip_rx, self.ssh.clone(), input.clone(), emit.clone());
        let announce = announce(greeting, screen, input, emit);
        let ping = measure_round_trip(self.ssh.clone(), screen);

        tokio::select! {
            r = reader => r?,
            w = writer => w?,
            a = announce => a?,
            _ = clipboard => {}
            _ = ping => {}
        }
        anyhow::bail!("The connection to the Mac ended.")
    }
}

/// Report the connection once there's a picture. In fast mode, give up if none comes, so the
/// basic mode can have a go.
async fn announce(
    greeting: rfb::Greeting,
    screen: &SharedScreen,
    input: &UnboundedSender<Input>,
    emit: &Emit,
) -> Result<()> {
    let use_apple = greeting.apple.is_some();
    let start = tokio::time::Instant::now();
    let mut nudged = false;
    while use_apple {
        let (ready, w, h) = {
            let g = screen.lock().unwrap();
            (g.has_picture, g.fb.w as u16, g.fb.h as u16)
        };
        if ready {
            break;
        }
        if start.elapsed() > Duration::from_secs(10) {
            anyhow::bail!("The Mac didn't send a picture.");
        }
        if !nudged && start.elapsed() > Duration::from_secs(3) {
            nudged = true;
            let _ = input.send(Input::Apple(crate::apple::push_updates(w, h)));
            let _ = input.send(Input::Refresh { full: true, w, h });
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    emit.send(Event::Connected { name: greeting.name, apple: greeting.apple });
    std::future::pending().await
}

async fn measure_round_trip(ssh: Option<ssh::Session>, screen: &SharedScreen) {
    while let Some(s) = &ssh {
        let start = std::time::Instant::now();
        if s.send_ping().await.is_err() {
            break;
        }
        screen.lock().unwrap().stats.round_trip = Some(start.elapsed());
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    std::future::pending().await
}

async fn clipboard_loop(
    rx: &mut UnboundedReceiver<Clip>,
    ssh: Option<ssh::Session>,
    input: UnboundedSender<Input>,
    emit: Emit,
) {
    // What both sides last agreed on, so text doesn't bounce back and forth.
    let mut last = String::new();
    while let Some(request) = rx.recv().await {
        // A clipboard problem should never end the session, so failures are skipped.
        match (request, &ssh) {
            (Clip::Push(text), _) if text == last => {}
            (Clip::Push(text), Some(s)) => {
                if ssh::write_clipboard(s, &text).await.is_ok() {
                    last = text;
                }
            }
            (Clip::Push(text), None) => {
                let _ = input.send(Input::CutText(text.clone()));
                last = text;
            }
            (Clip::Pull { delay }, Some(s)) => {
                tokio::time::sleep(delay).await;
                if let Ok(text) = ssh::read_clipboard(s).await {
                    if !text.is_empty() && text != last {
                        last = text.clone();
                        emit.send(Event::Clipboard(text));
                    }
                }
            }
            // Without SSH, the Mac announces its clipboard itself if it supports that.
            (Clip::Pull { .. }, None) => {}
        }
    }
}
