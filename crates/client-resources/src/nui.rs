//! Loopback browser transport for client resource UIs. The game thread owns the
//! runtime; HTTP requests cross a bounded channel and are dispatched on tick.
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use crate::{ClientRuntime, ResourceStatus};
use serde_json::{json, Value};

struct Page {
    root: PathBuf,
    entry: String,
    files: Vec<String>,
}
struct Request {
    resource: String,
    name: String,
    data: Value,
    response: mpsc::Sender<Result<Value, String>>,
}
#[derive(Default)]
struct Shared {
    pages: HashMap<String, Page>,
    messages: HashMap<String, VecDeque<Value>>,
}

pub struct NuiHost {
    port: u16,
    token: String,
    shared: Arc<Mutex<Shared>>,
    requests: mpsc::Receiver<Request>,
    stopped: Arc<AtomicBool>,
    last_refresh: Option<Instant>,
}

impl NuiHost {
    pub fn bind() -> std::io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let mut bytes = [0u8; 24];
        getrandom::getrandom(&mut bytes).map_err(|e| std::io::Error::other(e.to_string()))?;
        let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let shared = Arc::new(Mutex::new(Shared::default()));
        let stopped = Arc::new(AtomicBool::new(false));
        let (tx, requests) = mpsc::sync_channel(32);
        let (state, stop, secret) = (shared.clone(), stopped.clone(), token.clone());
        std::thread::Builder::new()
            .name("6ixm-nui".into())
            .spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => serve(stream, port, &secret, &state, &tx),
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10))
                        }
                        Err(_) => break,
                    }
                }
            })?;
        Ok(Self {
            port,
            token,
            shared,
            requests,
            stopped,
            last_refresh: None,
        })
    }

    pub fn pump(&mut self, runtime: &ClientRuntime) {
        if self
            .last_refresh
            .is_none_or(|at| at.elapsed() >= Duration::from_secs(1))
        {
            self.last_refresh = Some(Instant::now());
            let pages = runtime
                .list()
                .into_iter()
                .filter_map(|resource| {
                    if resource.status != ResourceStatus::Started {
                        return None;
                    }
                    let manifest = resource.manifest?;
                    let entry = manifest.ui_page?;
                    let root = runtime
                        .resources_dir()
                        .join(&resource.name)
                        .canonicalize()
                        .ok()?;
                    Some((
                        resource.name,
                        Page {
                            root,
                            entry,
                            files: manifest.files,
                        },
                    ))
                })
                .collect();
            let mut shared = self.shared.lock().unwrap();
            shared.pages = pages;
            let names: Vec<_> = shared.pages.keys().cloned().collect();
            shared.messages.retain(|name, _| names.contains(name));
        }
        for (resource, message) in runtime.drain_nui_messages() {
            let mut shared = self.shared.lock().unwrap();
            if shared.pages.contains_key(&resource) {
                let queue = shared.messages.entry(resource).or_default();
                if queue.len() >= 128 {
                    queue.pop_front();
                }
                queue.push_back(message);
            }
        }
        for _ in 0..32 {
            let Ok(request) = self.requests.try_recv() else {
                break;
            };
            let response = runtime.nui_callback(&request.resource, &request.name, request.data);
            let _ = request.response.send(response);
        }
    }

    pub fn urls(&self) -> Vec<String> {
        self.shared
            .lock()
            .unwrap()
            .pages
            .iter()
            .map(|(name, page)| {
                format!(
                    "http://127.0.0.1:{}/{}/{}/{}",
                    self.port, self.token, name, page.entry
                )
            })
            .collect()
    }
}
impl Drop for NuiHost {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
    }
}

fn respond(stream: &mut TcpStream, code: u16, content_type: &str, body: &[u8]) {
    let reason = if code == 200 {
        "OK"
    } else if code == 404 {
        "Not Found"
    } else {
        "Bad Request"
    };
    let header = format!("HTTP/1.1 {code} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'self'; style-src 'self' 'unsafe-inline'; frame-ancestors 'none'\r\nConnection: close\r\n\r\n", body.len());
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body);
}
fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "json" => "application/json",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "svg" => "image/svg+xml",
        "woff2" => "font/woff2",
        "webp" => "image/webp",
        _ => "application/octet-stream",
    }
}
fn serve(
    mut stream: TcpStream,
    port: u16,
    token: &str,
    state: &Mutex<Shared>,
    tx: &mpsc::SyncSender<Request>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let mut request = Vec::new();
    let mut buffer = [0u8; 4096];
    let end = loop {
        let Ok(n) = stream.read(&mut buffer) else {
            return;
        };
        if n == 0 {
            return;
        }
        request.extend_from_slice(&buffer[..n]);
        if let Some(pos) = request.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if request.len() > 16384 {
            return;
        }
    };
    let Ok(header) = std::str::from_utf8(&request[..end]) else {
        return;
    };
    let mut lines = header.lines();
    let Some(line) = lines.next() else { return };
    let mut parts = line.split_whitespace();
    let (Some(method), Some(path)) = (parts.next(), parts.next()) else {
        return;
    };
    let method = method.to_owned();
    let path = path.split('?').next().unwrap_or("").to_owned();
    let headers: HashMap<String, String> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(k, v)| (k.to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    let expected_host = format!("127.0.0.1:{port}");
    let expected_origin = format!("http://{expected_host}");
    if headers.get("host") != Some(&expected_host)
        || headers.get("origin").is_some_and(|o| o != &expected_origin)
    {
        return;
    }
    let mut route = path.trim_start_matches('/').splitn(3, '/');
    if route.next() != Some(token) {
        respond(&mut stream, 404, "text/plain", b"Not found");
        return;
    }
    let (Some(resource), Some(file)) = (route.next(), route.next()) else {
        return;
    };
    if !state.lock().unwrap().pages.contains_key(resource) {
        respond(&mut stream, 404, "text/plain", b"Not found");
        return;
    }
    if method == "GET" && file == "__nui/messages" {
        let messages = state
            .lock()
            .unwrap()
            .messages
            .remove(resource)
            .unwrap_or_default();
        let data = serde_json::to_vec(&messages).unwrap_or_default();
        respond(&mut stream, 200, "application/json", &data);
        return;
    }
    if method == "POST" && file.starts_with("__nui/callback/") {
        if headers
            .get("content-type")
            .is_none_or(|v| !v.starts_with("application/json"))
        {
            return;
        }
        let length: usize = headers
            .get("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        if length > 65536 {
            return;
        }
        while request.len() < end + 4 + length {
            let Ok(n) = stream.read(&mut buffer) else {
                return;
            };
            if n == 0 {
                return;
            }
            request.extend_from_slice(&buffer[..n]);
        }
        let Ok(data) = serde_json::from_slice(&request[end + 4..end + 4 + length]) else {
            return;
        };
        let (reply, response) = mpsc::channel();
        let result = tx.try_send(Request {
            resource: resource.to_owned(),
            name: file[15..].to_owned(),
            data,
            response: reply,
        });
        let result = if result.is_ok() {
            response
                .recv_timeout(Duration::from_secs(2))
                .unwrap_or_else(|_| Err("callback timeout".into()))
        } else {
            Err("callback queue full".into())
        };
        let (status, data) = match result {
            Ok(value) => (200, value),
            Err(e) => (400, json!({"error":e})),
        };
        respond(
            &mut stream,
            status,
            "application/json",
            &serde_json::to_vec(&data).unwrap_or_default(),
        );
        return;
    }
    if method != "GET" {
        return;
    }
    let path = {
        let shared = state.lock().unwrap();
        let Some(page) = shared.pages.get(resource) else {
            return;
        };
        if file != page.entry && !page.files.iter().any(|f| f == file) {
            respond(&mut stream, 404, "text/plain", b"Not found");
            return;
        }
        crate::manifest::safe_join(&page.root, file)
            .ok()
            .and_then(|p| p.canonicalize().ok())
            .filter(|p| p.starts_with(&page.root))
    };
    let Some(path) = path else {
        respond(&mut stream, 404, "text/plain", b"Not found");
        return;
    };
    let Ok(metadata) = path.metadata() else {
        return;
    };
    if metadata.len() > 16 * 1024 * 1024 || !metadata.is_file() {
        return;
    }
    match std::fs::read(path) {
        Ok(data) => respond(&mut stream, 200, content_type(file), &data),
        Err(_) => respond(&mut stream, 404, "text/plain", b"Not found"),
    }
}
