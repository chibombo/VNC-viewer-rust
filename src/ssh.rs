//! The encrypted tunnel, using the Mac's built-in Remote Login.

use anyhow::{bail, Context, Result};
use russh::client::{self, AuthResult, Handle, KeyboardInteractiveAuthResponse};
use russh::keys::{HashAlg, PublicKeyOrCertificate};
use russh::ChannelMsg;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;
use zeroize::Zeroizing;

/// Asks the user about a Mac this app hasn't seen before.
pub struct HostKeyQuestion {
    pub algorithm: String,
    pub fingerprint: String,
    pub answer: oneshot::Sender<bool>,
}

pub enum HostKeyVerdict {
    /// Same identity as last time, or approved by the user just now.
    Trusted,
    /// Not the identity the user approved before.
    Changed { expected: String, actual: String },
    Declined,
}

pub struct Client {
    known: Option<String>,
    ask: Box<dyn Fn(HostKeyQuestion) + Send + Sync>,
    verdict: Arc<Mutex<Option<HostKeyVerdict>>>,
}

impl client::Handler for Client {
    type Error = russh::Error;

    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = key else {
            return Ok(false);
        };
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        let verdict = match &self.known {
            Some(known) if *known == fingerprint => HostKeyVerdict::Trusted,
            Some(known) => {
                HostKeyVerdict::Changed { expected: known.clone(), actual: fingerprint }
            }
            None => {
                let (answer, reply) = oneshot::channel();
                let algorithm = key.algorithm().to_string();
                (self.ask)(HostKeyQuestion { algorithm, fingerprint, answer });
                match reply.await {
                    Ok(true) => HostKeyVerdict::Trusted,
                    _ => HostKeyVerdict::Declined,
                }
            }
        };
        let ok = matches!(verdict, HostKeyVerdict::Trusted);
        *self.verdict.lock().unwrap() = Some(verdict);
        Ok(ok)
    }
}

pub type Session = Arc<Handle<Client>>;

pub async fn connect(
    host: &str,
    port: u16,
    username: &str,
    password: &str,
    known: Option<String>,
    ask: Box<dyn Fn(HostKeyQuestion) + Send + Sync>,
) -> Result<Session> {
    let mut config = client::Config::default();
    config.window_size = 8 * 1024 * 1024;
    config.nodelay = true;
    config.keepalive_interval = Some(Duration::from_secs(15));
    config.keepalive_max = 3;
    let config = Arc::new(config);
    let stream = crate::session::dial(host, port).await.with_context(|| {
        format!(
            "Couldn't reach {host} for the encrypted connection. Check that the Mac is awake, on \
             the same network, and that Remote Login is on."
        )
    })?;

    let verdict = Arc::new(Mutex::new(None));
    let handler = Client { known, ask, verdict: verdict.clone() };
    let mut session = match client::connect_stream(config, stream, handler).await {
        Ok(s) => s,
        Err(e) => match verdict.lock().unwrap().take() {
            Some(HostKeyVerdict::Changed { expected, actual }) => bail!(
                "This Mac's identity has changed since you last connected, so I stopped before \
                 sending your password.\n\nThat's normal if you reinstalled macOS or this address \
                 now belongs to a different computer. Otherwise, someone may be intercepting the \
                 connection.\n\nExpected {expected}\nGot {actual}"
            ),
            Some(HostKeyVerdict::Declined) => bail!("Cancelled. Your password was not sent."),
            _ => return Err(e).context("The encrypted connection couldn't be set up."),
        },
    };

    if !authenticate(&mut session, username, password).await? {
        bail!(
            "The Mac didn't accept that username and password. Use the short account name (run \
             whoami in Terminal), and check that this user is allowed under Remote Login."
        );
    }
    Ok(Arc::new(session))
}

async fn authenticate(s: &mut Handle<Client>, username: &str, password: &str) -> Result<bool> {
    let methods = match s.authenticate_password(username, password).await? {
        AuthResult::Success => return Ok(true),
        AuthResult::Failure { remaining_methods, .. } => remaining_methods,
    };
    // Some setups only accept the password through the question-and-answer method. Skip it when
    // the plain method was available, because then the password is simply wrong.
    if methods.contains(&russh::MethodKind::Password)
        || !methods.contains(&russh::MethodKind::KeyboardInteractive)
    {
        return Ok(false);
    }
    let mut step = s.authenticate_keyboard_interactive_start(username, None::<String>).await?;
    for _ in 0..4 {
        match step {
            KeyboardInteractiveAuthResponse::Success => return Ok(true),
            KeyboardInteractiveAuthResponse::Failure { .. } => return Ok(false),
            KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } => {
                let answers = prompts
                    .iter()
                    .map(|p| if p.echo { String::new() } else { password.to_string() })
                    .collect();
                step = s.authenticate_keyboard_interactive_respond(answers).await?;
            }
        }
    }
    Ok(false)
}

/// Open the Mac's own screen sharing port from inside the tunnel.
pub async fn open_screen_sharing(
    s: &Session,
    port: u16,
) -> Result<russh::ChannelStream<client::Msg>> {
    let channel = s
        .channel_open_direct_tcpip("127.0.0.1", port as u32, "127.0.0.1", 0)
        .await
        .context(
            "Signed in to the Mac, but Screen Sharing isn't answering. Turn it on under System \
             Settings > General > Sharing.",
        )?;
    Ok(channel.into_stream())
}

const CLIPBOARD_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CLIPBOARD: usize = 5 * 1024 * 1024;

/// Put text on the Mac's clipboard. `pbcopy` handles every language, unlike VNC's own message.
pub async fn write_clipboard(s: &Session, text: &str) -> Result<()> {
    let work = async {
        let mut ch = s.channel_open_session().await?;
        ch.exec(true, "/usr/bin/env LC_CTYPE=UTF-8 /usr/bin/pbcopy").await?;
        ch.data(text.as_bytes()).await?;
        ch.eof().await?;
        while ch.wait().await.is_some() {}
        Ok(())
    };
    tokio::time::timeout(CLIPBOARD_TIMEOUT, work).await?
}

pub async fn read_clipboard(s: &Session) -> Result<String> {
    let work = async {
        let mut ch = s.channel_open_session().await?;
        ch.exec(true, "/usr/bin/env LC_CTYPE=UTF-8 /usr/bin/pbpaste").await?;
        let mut out = Zeroizing::new(Vec::new());
        while let Some(msg) = ch.wait().await {
            if let ChannelMsg::Data { data } = msg {
                out.extend_from_slice(&data);
                if out.len() > MAX_CLIPBOARD {
                    bail!("The Mac's clipboard is too large to share.");
                }
            }
        }
        Ok(String::from_utf8_lossy(&out).into_owned())
    };
    tokio::time::timeout(CLIPBOARD_TIMEOUT, work).await?
}
