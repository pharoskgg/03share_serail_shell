/* @file
 * @note    内置局域网网页服务：私有地址监听、静态资源和动态启停
 * @brief   通过现有 ShareCore WebSocket 协议共享终端与串口会话
 */

use std::collections::HashSet;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use if_addrs::{get_if_addrs, IfAddr};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::{conn, Shared};
use crate::protocol::WebClientStatus;

const MAX_HTTP_HEADER: usize = 8192;
const HTTP_TIMEOUT: Duration = Duration::from_secs(5);
static CONFIG_WRITE_ID: AtomicU64 = AtomicU64::new(1);

/* Web 配置只存认证摘要，不保存可直接使用的令牌 */
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct WebClientConfig {
    pub enabled: bool,
    pub require_authentication: bool,
    pub token_sha256: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct WebClientSnapshot {
    pub config: WebClientConfig,
    pub revision: u64,
}

pub(crate) fn load_config(home: &Path) -> anyhow::Result<WebClientConfig> {
    let path = crate::paths::web_client_config_path(home);
    match std::fs::read(&path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(WebClientConfig::default()),
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn save_config(home: &Path, config: &WebClientConfig) -> anyhow::Result<()> {
    let path = crate::paths::web_client_config_path(home);
    let directory = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("invalid Web config path"))?;
    std::fs::create_dir_all(directory)?;
    let sequence = CONFIG_WRITE_ID.fetch_add(1, Ordering::Relaxed);
    let temporary = directory.join(format!("web-client-{}-{sequence}.tmp", std::process::id()));
    let bytes = serde_json::to_vec_pretty(config)?;
    let write_result = (|| -> anyhow::Result<()> {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::rename(&temporary, &path)?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    write_result
}

pub(crate) async fn run(shared: Arc<Shared>, mut config_rx: watch::Receiver<WebClientSnapshot>) {
    let mut core_shutdown = shared.shutdown.subscribe();
    loop {
        let snapshot = config_rx.borrow_and_update().clone();
        let config = snapshot.config.clone();
        if !config.enabled {
            shared.web_status.send_replace(WebClientStatus::default());
            acknowledge_config(&shared, snapshot.revision);
            tokio::select! {
                changed = config_rx.changed() => if changed.is_err() { return; },
                _ = wait_stopped(&mut core_shutdown) => return,
            }
            continue;
        }

        let (addresses, listeners) = match bind_private_listeners().await {
            Ok((addresses, listeners)) if !listeners.is_empty() => (addresses, listeners),
            Ok(_) => {
                shared.web_status.send_replace(WebClientStatus {
                    enabled: false,
                    require_authentication: config.require_authentication,
                    urls: Vec::new(),
                    error: Some("找不到可用的私有局域网地址。".into()),
                });
                acknowledge_config(&shared, snapshot.revision);
                tokio::select! {
                    changed = config_rx.changed() => if changed.is_err() { return; },
                    _ = wait_stopped(&mut core_shutdown) => return,
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {},
                }
                continue;
            }
            Err(error) => {
                shared.web_status.send_replace(WebClientStatus {
                    enabled: false,
                    require_authentication: config.require_authentication,
                    urls: Vec::new(),
                    error: Some(format!("无法启动局域网网页服务：{error}")),
                });
                acknowledge_config(&shared, snapshot.revision);
                tokio::select! {
                    changed = config_rx.changed() => if changed.is_err() { return; },
                    _ = wait_stopped(&mut core_shutdown) => return,
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {},
                }
                continue;
            }
        };

        let urls: Vec<String> = listeners.iter().map(|(listener, _)| listener_url(listener)).collect();
        shared.web_status.send_replace(WebClientStatus {
            enabled: true,
            require_authentication: config.require_authentication,
            urls,
            error: None,
        });

        let (stop_tx, stop_rx) = watch::channel(false);
        let mut listeners_tasks = JoinSet::new();
        for (listener, origin) in listeners {
            listeners_tasks.spawn(serve_listener(
                listener,
                Arc::clone(&shared),
                config.clone(),
                origin,
                stop_rx.clone(),
            ));
        }
        acknowledge_config(&shared, snapshot.revision);

        let address_signature: HashSet<IpAddr> = addresses.into_iter().collect();

        tokio::select! {
            changed = config_rx.changed() => {
                if changed.is_err() {
                    stop_tx.send_replace(true);
                    drain_listeners(&mut listeners_tasks).await;
                    return;
                }
            }
            _ = wait_stopped(&mut core_shutdown) => {
                stop_tx.send_replace(true);
                drain_listeners(&mut listeners_tasks).await;
                return;
            }
            _ = wait_for_address_change(address_signature) => {}
            _ = listeners_tasks.join_next() => {}
        }
        stop_tx.send_replace(true);
        drain_listeners(&mut listeners_tasks).await;
        shared.web_status.send_replace(WebClientStatus::default());
    }
}

fn acknowledge_config(shared: &Shared, revision: u64) {
    shared.web_applied_revision.send_replace(revision);
}

async fn drain_listeners(tasks: &mut JoinSet<()>) {
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
}

async fn wait_stopped(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|stopped| *stopped).await;
}

async fn wait_for_address_change(signature: HashSet<IpAddr>) {
    loop {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let changed = private_addresses()
            .map(|current| current.into_iter().collect::<HashSet<_>>() != signature)
            .unwrap_or(true);
        if changed {
            return;
        }
    }
}

async fn bind_private_listeners() -> anyhow::Result<(Vec<IpAddr>, Vec<(TcpListener, String)>)> {
    let addresses = private_addresses()?;
    let signature = addresses.clone();
    let mut bound = Vec::new();
    let mut selected_port = None;
    let mut last_error = None;
    for address in addresses {
        let port = selected_port.unwrap_or(0);
        match TcpListener::bind(SocketAddr::new(address, port)).await {
            Ok(listener) => {
                selected_port = Some(listener.local_addr()?.port());
                let origin = listener_url(&listener).trim_end_matches('/').to_string();
                bound.push((listener, origin));
            }
            Err(error) => last_error = Some(error),
        }
    }
    if bound.is_empty() {
        if let Some(error) = last_error {
            return Err(error.into());
        }
    }
    Ok((signature, bound))
}

fn private_addresses() -> anyhow::Result<Vec<IpAddr>> {
    let mut addresses: Vec<IpAddr> = get_if_addrs()?
        .into_iter()
        .filter_map(|interface| match interface.addr {
            IfAddr::V4(info) if is_private_v4(info.ip) => Some(IpAddr::V4(info.ip)),
            IfAddr::V6(info) if is_private_v6(info.ip) => Some(IpAddr::V6(info.ip)),
            _ => None,
        })
        .collect();
    addresses.sort();
    let mut unique = HashSet::new();
    addresses.retain(|address| unique.insert(*address));
    Ok(addresses)
}

fn is_private_v4(address: Ipv4Addr) -> bool {
    address.is_private() && !address.is_loopback()
}

fn is_private_v6(address: Ipv6Addr) -> bool {
    let first = address.octets()[0];
    first & 0xfe == 0xfc
}

fn listener_url(listener: &TcpListener) -> String {
    match listener.local_addr() {
        Ok(SocketAddr::V4(address)) => format!("http://{address}"),
        Ok(SocketAddr::V6(address)) => format!("http://[{}]:{}", address.ip(), address.port()),
        Err(_) => String::new(),
    }
}

async fn serve_listener(
    listener: TcpListener,
    shared: Arc<Shared>,
    config: WebClientConfig,
    origin: String,
    mut stop: watch::Receiver<bool>,
) {
    let (remote_stop_tx, remote_stop_rx) = watch::channel(false);
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                };
                let shared = Arc::clone(&shared);
                let config = config.clone();
                let origin = origin.clone();
                let remote_stop = remote_stop_rx.clone();
                connections.spawn(async move {
                    handle_http_or_websocket(stream, shared, config, origin, remote_stop).await;
                });
            }
            _ = wait_stopped(&mut stop) => break,
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
    remote_stop_tx.send_replace(true);
    connections.abort_all();
    while connections.join_next().await.is_some() {}
}

async fn handle_http_or_websocket(
    mut stream: TcpStream,
    shared: Arc<Shared>,
    config: WebClientConfig,
    origin: String,
    shutdown: watch::Receiver<bool>,
) {
    let line = match timeout(HTTP_TIMEOUT, peek_request_line(&stream)).await {
        Ok(Ok(line)) => line,
        _ => return,
    };
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let path = parts.next().unwrap_or_default().split('?').next().unwrap_or_default();
    if method == "GET" && path == "/v1" {
        conn::handle_web_connection(stream, shared, config, origin, shutdown).await;
        return;
    }

    let mut request = vec![0u8; MAX_HTTP_HEADER];
    let mut received = 0;
    let header_end = timeout(HTTP_TIMEOUT, async {
        loop {
            if received == request.len() {
                return None;
            }
            let count = stream.read(&mut request[received..]).await.ok()?;
            if count == 0 {
                return None;
            }
            received += count;
            if request[..received].windows(4).any(|window| window == b"\r\n\r\n") {
                return Some(());
            }
        }
    })
    .await;
    if !matches!(header_end, Ok(Some(()))) {
        let _ = respond(&mut stream, 400, "text/plain; charset=utf-8", "Bad Request").await;
        return;
    }

    match (method, path) {
        ("GET", "/") | ("GET", "/index.html") => {
            let _ = respond(
                &mut stream,
                200,
                "text/html; charset=utf-8",
                include_str!("web_assets/index.html"),
            )
            .await;
        }
        ("GET", "/app.js") => {
            let _ = respond(
                &mut stream,
                200,
                "text/javascript; charset=utf-8",
                include_str!("web_assets/app.js"),
            )
            .await;
        }
        ("GET", "/style.css") => {
            let _ = respond(
                &mut stream,
                200,
                "text/css; charset=utf-8",
                include_str!("web_assets/style.css"),
            )
            .await;
        }
        ("GET", "/xterm.js") => {
            let _ = respond(
                &mut stream,
                200,
                "text/javascript; charset=utf-8",
                include_str!("web_assets/vendor/xterm.js"),
            )
            .await;
        }
        ("GET", "/xterm.css") => {
            let _ = respond(
                &mut stream,
                200,
                "text/css; charset=utf-8",
                include_str!("web_assets/vendor/xterm.css"),
            )
            .await;
        }
        ("GET", "/xterm-license") => {
            let _ = respond(
                &mut stream,
                200,
                "text/plain; charset=utf-8",
                include_str!("web_assets/vendor/xterm-LICENSE.txt"),
            )
            .await;
        }
        ("GET", "/status") => {
            let status = serde_json::json!({ "requireAuthentication": config.require_authentication });
            let _ = respond(&mut stream, 200, "application/json; charset=utf-8", &status.to_string()).await;
        }
        _ => {
            let _ = respond(&mut stream, 404, "text/plain; charset=utf-8", "Not Found").await;
        }
    }
}

async fn peek_request_line(stream: &TcpStream) -> io::Result<String> {
    let mut buffer = vec![0u8; MAX_HTTP_HEADER];
    loop {
        let count = stream.peek(&mut buffer).await?;
        if count == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "连接已关闭"));
        }
        if let Some(end) = buffer[..count].windows(2).position(|window| window == b"\r\n") {
            return Ok(String::from_utf8_lossy(&buffer[..end]).into_owned());
        }
        if count == buffer.len() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "HTTP 请求头过长"));
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn respond(stream: &mut TcpStream, status: u16, content_type: &str, body: &str) -> io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        _ => "Not Found",
    };
    let headers = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'self'; connect-src 'self' ws:; style-src 'self' 'unsafe-inline'; script-src 'self'; img-src 'self' data:; font-src 'self' data:\r\n\r\n",
        body.len()
    );
    stream.write_all(headers.as_bytes()).await?;
    stream.write_all(body.as_bytes()).await?;
    stream.shutdown().await
}
