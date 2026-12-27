//! `wrap desktop`: Wayland apps in the VM, composited in the browser by
//! [wland](https://github.com/pithings/wland).
//!
//! The relay listens on the VM's loopback only and has no authentication, so
//! wrap is the way in: it listens on the host, asks for a token, and carries
//! each connection into the VM over an exec stream. Nothing is published, and
//! nothing is reachable once this process ends.

use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    net::{IpAddr, SocketAddr, ToSocketAddrs},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use microsandbox::{ExecEvent, Sandbox};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

use crate::{presence_dir, ui::Ui};

const INSTALL: &str = include_str!("../resources/desktop-install.sh");
const RUN: &str = include_str!("../resources/desktop-run.sh");
const READY: &str = "wrap-desktop-ready";
/// Where the relay listens inside the VM.
const RELAY_PORT: u16 = 8765;
pub const DEFAULT_PORT: u16 = 6080;
const HEAD_LIMIT: usize = 32 * 1024;
const STOP: &str = r#"pid=$(cat "/tmp/wrap-wland-$(id -u)/session.pid" 2>/dev/null) || exit 0
pkill -TERM -s "$pid" || exit 0
sleep 1
pkill -KILL -s "$pid" || true"#;

/// A file of VM `name`'s desktop, beside its presence locks.
pub fn state_file(name: &str, file: &str) -> Result<PathBuf> {
    Ok(presence_dir(name)?.join(file))
}

/// The lock one desktop per folder holds, and whether it was free to take.
pub fn lock(name: &str) -> Result<(File, bool)> {
    let path = state_file(name, "desktop.lock")?;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    let free = lock.try_lock().is_ok();
    Ok((lock, free))
}

/// Bind where asked. Without `--port`, fall back to any free port.
pub async fn listen(host: &str, port: Option<u16>) -> Result<TcpListener> {
    let wanted = port.unwrap_or(DEFAULT_PORT);
    let address = (host, wanted)
        .to_socket_addrs()
        .with_context(|| format!("resolve --host {host}"))?
        .next()
        .with_context(|| format!("--host {host} has no address"))?;
    match TcpListener::bind(address).await {
        Ok(listener) => Ok(listener),
        Err(err) if port.is_none() && err.kind() == std::io::ErrorKind::AddrInUse => {
            TcpListener::bind(SocketAddr::new(address.ip(), 0))
                .await
                .with_context(|| format!("listen on {}", address.ip()))
        }
        Err(err) => Err(err).with_context(|| format!("listen on {address}")),
    }
}

/// Serve the desktop until `disconnect` resolves or the VM side ends, then
/// shut everything in the VM down again.
pub async fn serve(
    ui: &Ui,
    sandbox: Sandbox,
    name: &str,
    listener: TcpListener,
    open: bool,
    disconnect: impl Future<Output = u8>,
) -> Result<()> {
    let sandbox = Arc::new(sandbox);
    tokio::pin!(disconnect);
    let started = async {
        install(&sandbox).await?;
        start(&sandbox).await
    };
    let mut guest = tokio::select! {
        guest = started => guest?,
        _ = &mut disconnect => {
            stop(&sandbox).await;
            return Ok(());
        }
    };

    let token = token(&state_file(name, "desktop.token")?)?;
    let address = listener.local_addr().context("listener address")?;
    let url = url(address, &token);
    fs::write(state_file(name, "desktop.url")?, &url).context("record desktop URL")?;
    println!("desktop: {url}");
    eprintln!("Ctrl-C disconnects and shuts the desktop down");
    if !address.ip().is_loopback() {
        ui.warn(
            "this is plain HTTP on a network address: anyone on the path can read what you type. \
             Prefer a tunnel or an HTTPS proxy.",
        );
    }
    if open {
        open_browser(&url);
    }

    let accept = async {
        loop {
            let (connection, _) = listener.accept().await.context("accept")?;
            let (sandbox, token) = (sandbox.clone(), token.clone());
            tokio::spawn(async move {
                if let Err(err) = tunnel(connection, &sandbox, &token, address.port()).await {
                    Ui::stderr().warn(&format!("desktop connection: {err:#}"));
                }
            });
        }
    };
    let outcome: Result<()> = tokio::select! {
        _ = &mut disconnect => Ok(()),
        err = accept => err,
        _ = async { while !matches!(guest.recv().await, Some(ExecEvent::Exited { .. }) | None) {} } => {
            Err(anyhow::anyhow!("the desktop stopped inside the VM"))
        }
    };
    let _ = fs::remove_file(state_file(name, "desktop.url")?);
    stop(&sandbox).await;
    outcome
}

async fn install(sandbox: &Sandbox) -> Result<()> {
    let mut handle = sandbox
        .exec_stream_with("/bin/sh", |e| e.args(["-c", INSTALL]))
        .await
        .context("install the desktop")?;
    let mut code = None;
    while let Some(event) = handle.recv().await {
        match event {
            ExecEvent::Stdout(chunk) | ExecEvent::Stderr(chunk) => {
                std::io::stderr().write_all(&chunk).ok();
            }
            ExecEvent::Exited { code: exited } => code = Some(exited),
            ExecEvent::Failed(err) => bail!("install the desktop: {err:?}"),
            _ => {}
        }
    }
    match code {
        Some(0) => Ok(()),
        _ => bail!("installing the desktop failed (see above; `wrap log` lists blocked hosts)"),
    }
}

async fn start(sandbox: &Sandbox) -> Result<microsandbox::sandbox::exec::ExecHandle> {
    // A wrap that was killed outright leaves its desktop running.
    stop(sandbox).await;
    let port = RELAY_PORT.to_string();
    let mut handle = sandbox
        .exec_stream_with("setsid", |e| {
            e.args(["--wait", "/bin/sh", "-c", RUN, "wrap-desktop", &port])
                .env("WRAP_DESKTOP_AUTOSTART", "0")
        })
        .await
        .context("start the desktop")?;
    let mut errors = Vec::new();
    while let Some(event) = handle.recv().await {
        match event {
            ExecEvent::Stdout(chunk) if String::from_utf8_lossy(&chunk).contains(READY) => {
                return Ok(handle);
            }
            ExecEvent::Stderr(chunk) => errors.extend_from_slice(&chunk),
            ExecEvent::Exited { .. } | ExecEvent::Failed(_) => break,
            _ => {}
        }
    }
    bail!(
        "the desktop did not start: {}",
        String::from_utf8_lossy(&errors).trim()
    )
}

async fn stop(sandbox: &Sandbox) {
    let _ = sandbox.exec_with("/bin/sh", |e| e.args(["-c", STOP])).await;
}

/// Carry one browser connection to the relay.
async fn tunnel(
    mut connection: TcpStream,
    sandbox: &Sandbox,
    token: &str,
    port: u16,
) -> Result<()> {
    let Some(request) = tokio::time::timeout(Duration::from_secs(10), read_head(&mut connection))
        .await
        .ok()
        .flatten()
    else {
        return Ok(());
    };
    let head = match gate(&request, token, &format!("wrap_desktop_{port}")) {
        Gate::Forward(head) => head,
        Gate::Answer(response) => {
            connection.write_all(response.as_bytes()).await.ok();
            return Ok(());
        }
    };

    let target = format!("TCP:127.0.0.1:{RELAY_PORT}");
    let mut relay = sandbox
        .exec_stream_with("socat", |e| e.args(["-", &target]).stdin_pipe())
        .await
        .context("reach the relay")?;
    let stdin = relay.take_stdin().context("tunnel stdin")?;
    stdin.write(&head).await.context("send request")?;
    let (mut from_browser, mut to_browser) = connection.into_split();
    let upload = async {
        let mut buffer = vec![0; 16 * 1024];
        loop {
            match from_browser.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    if stdin.write(&buffer[..read]).await.is_err() {
                        break;
                    }
                }
            }
        }
    };
    let download = async {
        while let Some(event) = relay.recv().await {
            match event {
                ExecEvent::Stdout(chunk) => {
                    if to_browser.write_all(&chunk).await.is_err() {
                        break;
                    }
                }
                ExecEvent::Exited { .. } | ExecEvent::Failed(_) => break,
                _ => {}
            }
        }
    };
    // Either side hanging up ends the connection.
    tokio::select! {
        _ = upload => {}
        _ = download => {}
    }
    let _ = relay.kill().await;
    Ok(())
}

/// Read up to the end of the request headers, keeping whatever followed.
async fn read_head(connection: &mut TcpStream) -> Option<Vec<u8>> {
    let mut request = Vec::new();
    let mut buffer = [0; 4096];
    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        let read = connection.read(&mut buffer).await.ok()?;
        if read == 0 || request.len() + read > HEAD_LIMIT {
            return None;
        }
        request.extend_from_slice(&buffer[..read]);
    }
    Some(request)
}

enum Gate {
    Forward(Vec<u8>),
    Answer(String),
}

/// Who gets through: a `?token=` visit is traded for a cookie, and every
/// connection after that needs the cookie.
fn gate(request: &[u8], token: &str, cookie: &str) -> Gate {
    let refuse = || {
        Gate::Answer(
            "HTTP/1.1 401 Unauthorized\r\ncontent-type: text/plain\r\nconnection: close\r\n\r\n\
             Open the link that `wrap desktop` printed.\n"
                .to_string(),
        )
    };
    let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
        return refuse();
    };
    let Ok(head) = std::str::from_utf8(&request[..end]) else {
        return refuse();
    };
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap_or_default();
    let headers: Vec<(&str, &str)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name, value.trim()))
        .collect();

    let target = first.split(' ').nth(1).unwrap_or_default();
    if let Some((path, query)) = target.split_once('?')
        && query
            .split('&')
            .any(|pair| pair.strip_prefix("token=").is_some_and(|t| same(t, token)))
    {
        // `//host` would send the browser elsewhere.
        let path = format!("/{}", path.trim_start_matches(['/', '\\']));
        return Gate::Answer(format!(
            "HTTP/1.1 303 See Other\r\nlocation: {path}\r\n\
             set-cookie: {cookie}={token}; Path=/; HttpOnly; SameSite=Strict\r\n\
             content-length: 0\r\nconnection: close\r\n\r\n"
        ));
    }

    let signed_in = headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("cookie"))
        .flat_map(|(_, value)| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .any(|(name, value)| name == cookie && same(value, token));
    if !signed_in {
        return refuse();
    }

    // Only the first request of a connection is checked, so allow only one
    // unless it turns into a WebSocket.
    let upgrade = headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("upgrade"));
    let mut forwarded = format!("{first}\r\n");
    for (name, value) in &headers {
        if upgrade || !name.eq_ignore_ascii_case("connection") {
            forwarded.push_str(&format!("{name}: {value}\r\n"));
        }
    }
    if !upgrade {
        forwarded.push_str("Connection: close\r\n");
    }
    forwarded.push_str("\r\n");
    let mut bytes = forwarded.into_bytes();
    bytes.extend_from_slice(&request[end + 4..]);
    Gate::Forward(bytes)
}

/// Compare without stopping at the first difference.
fn same(given: &str, expected: &str) -> bool {
    given.len() == expected.len()
        && given
            .bytes()
            .zip(expected.bytes())
            .fold(0, |diff, (a, b)| diff | (a ^ b))
            == 0
}

/// The folder's desktop token, made once so a saved link keeps working.
fn token(path: &Path) -> Result<String> {
    if let Ok(token) = fs::read_to_string(path)
        && token.len() == 32
    {
        return Ok(token);
    }
    let mut bytes = [0; 16];
    File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut bytes))
        .context("read /dev/urandom")?;
    let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let _ = fs::remove_file(path);
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut file| file.write_all(token.as_bytes()))
        .with_context(|| format!("write {}", path.display()))?;
    Ok(token)
}

fn url(address: SocketAddr, token: &str) -> String {
    let host = match address.ip() {
        ip if ip.is_unspecified() => hostname::get()
            .ok()
            .and_then(|name| name.into_string().ok())
            .unwrap_or_else(|| "127.0.0.1".to_string()),
        IpAddr::V6(ip) => format!("[{ip}]"),
        ip => ip.to_string(),
    };
    format!("http://{host}:{}/?token={token}", address.port())
}

pub fn open_browser(url: &str) {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    // No opener is fine: the link is printed.
    let _ = Command::new(opener)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    fn answer(request: &str) -> String {
        match gate(request.as_bytes(), TOKEN, "wrap_desktop_6080") {
            Gate::Forward(bytes) => String::from_utf8(bytes).unwrap(),
            Gate::Answer(response) => response,
        }
    }

    #[test]
    fn strangers_are_refused() {
        for request in [
            "GET / HTTP/1.1\r\nHost: x\r\n\r\n",
            "GET /?token=wrong HTTP/1.1\r\n\r\n",
            "GET /ws HTTP/1.1\r\nCookie: wrap_desktop_6080=wrong\r\nUpgrade: websocket\r\n\r\n",
            // Another desktop's cookie, sent along because ports share them.
            &format!("GET / HTTP/1.1\r\nCookie: wrap_desktop_6081={TOKEN}\r\n\r\n"),
        ] {
            assert!(answer(request).starts_with("HTTP/1.1 401"), "{request}");
        }
    }

    #[test]
    fn the_link_is_traded_for_a_cookie() {
        let response = answer(&format!(
            "GET //evil.example?token={TOKEN} HTTP/1.1\r\n\r\n"
        ));
        assert!(response.starts_with("HTTP/1.1 303"));
        assert!(response.contains("location: /evil.example\r\n"));
        assert!(response.contains(&format!("set-cookie: wrap_desktop_6080={TOKEN};")));
    }

    #[test]
    fn signed_in_requests_go_through_one_per_connection() {
        let cookie = format!("Cookie: a=b; wrap_desktop_6080={TOKEN}");
        let page = answer(&format!(
            "GET / HTTP/1.1\r\n{cookie}\r\nConnection: keep-alive\r\n\r\n"
        ));
        assert!(page.ends_with("Connection: close\r\n\r\n"), "{page}");
        assert!(!page.contains("keep-alive"));
        let socket = answer(&format!(
            "GET /ws HTTP/1.1\r\n{cookie}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\nrest"
        ));
        assert!(socket.contains("Connection: Upgrade\r\n"));
        assert!(socket.ends_with("\r\n\r\nrest"));
    }
}
