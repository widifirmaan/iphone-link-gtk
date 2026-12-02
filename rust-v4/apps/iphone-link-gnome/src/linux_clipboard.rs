use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use gtk::prelude::*;
use url::Url;

thread_local! {
    static CLIPBOARD_UI_PUMP: RefCell<Option<Rc<RefCell<dyn FnMut()>>>> = RefCell::new(None);
}

static CLIPBOARD_WAKE_QUEUED: AtomicBool = AtomicBool::new(false);

fn request_clipboard_ui_pump() {
    if !CLIPBOARD_WAKE_QUEUED.swap(true, Ordering::AcqRel) {
        gtk::glib::MainContext::default().invoke(|| {
            let cb = CLIPBOARD_UI_PUMP.with(|slot| slot.borrow().clone());
            if let Some(cb) = cb {
                if let Ok(mut f) = cb.try_borrow_mut() {
                    (f)();
                }
            } else {
                CLIPBOARD_WAKE_QUEUED.store(false, Ordering::Release);
            }
        });
    }
}

#[cfg(target_os = "linux")]
fn wait_clipboard_listener_readable(listener: &TcpListener, timeout_ms: i32) {
    use std::ffi::{c_int, c_short, c_ulong};
    use std::os::fd::AsRawFd;

    #[repr(C)]
    struct PollFd {
        fd: c_int,
        events: c_short,
        revents: c_short,
    }
    const POLLIN: c_short = 0x0001;
    unsafe extern "C" {
        fn poll(fds: *mut PollFd, nfds: c_ulong, timeout: c_int) -> c_int;
    }

    let mut pfd = PollFd {
        fd: listener.as_raw_fd(),
        events: POLLIN,
        revents: 0,
    };
    unsafe {
        let _ = poll(&mut pfd, 1, timeout_ms);
    }
}

#[cfg(not(target_os = "linux"))]
fn wait_clipboard_listener_readable(_listener: &TcpListener, timeout_ms: i32) {
    thread::sleep(Duration::from_millis(timeout_ms.max(10) as u64));
}

const DEFAULT_PORT: u16 = 8765;
const MAX_HEADER_BYTES: usize = 8 * 1024;
const MAX_BODY_BYTES: usize = 8 * 1024;

pub struct ClipboardServer {
    endpoint: Option<String>,
    stop_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl ClipboardServer {
    pub fn start(updates: Sender<(String, SyncSender<bool>)>) -> io::Result<Self> {
        let bind_host = iphone_link_apple::connection::bind_host_ipv4();
        let listener = TcpListener::bind(format!("{bind_host}:{DEFAULT_PORT}"))
            .or_else(|_| TcpListener::bind(format!("{bind_host}:0")))?;
        let port = listener.local_addr()?.port();
        listener.set_nonblocking(true)?;

        let endpoint = (bind_host != "127.0.0.1")
            .then(primary_lan_ipv4)
            .flatten()
            .map(|ip| format!("http://{ip}:{port}/c?u="));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let worker_stop_flag = stop_flag.clone();
        let worker = thread::Builder::new()
            .name("iphone-clipboard-http".to_string())
            .spawn(move || {
                while !worker_stop_flag.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            handle_connection(stream, &updates);
                            request_clipboard_ui_pump();
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            wait_clipboard_listener_readable(&listener, 500);
                        }
                        Err(error) => {
                            eprintln!("iPhone clipboard listener error: {error}");
                            wait_clipboard_listener_readable(&listener, 500);
                        }
                    }
                }
            })?;

        Ok(Self {
            endpoint,
            stop_flag,
            worker: Some(worker),
        })
    }

    pub fn is_lan_reachable(&self) -> bool {
        self.endpoint.is_some()
    }

    pub fn endpoint_url(&self) -> Option<&str> {
        self.endpoint.as_deref()
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for ClipboardServer {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn attach_clipboard_updates(updates: Receiver<(String, SyncSender<bool>)>, status: gtk::Label) {
    let cb: Rc<RefCell<dyn FnMut()>> = Rc::new(RefCell::new(move || {
        CLIPBOARD_WAKE_QUEUED.store(false, Ordering::Release);
        while let Ok((text, response)) = updates.try_recv() {
            let copied = if let Some(display) = gtk::gdk::Display::default() {
                display.clipboard().set_text(&text);
                status.set_label("A validated iPhone link was copied to the PC clipboard.");
                true
            } else {
                status.set_label("Could not access the desktop clipboard.");
                false
            };
            let _ = response.send(copied);
        }
    }));
    CLIPBOARD_UI_PUMP.with(|slot| {
        *slot.borrow_mut() = Some(cb.clone());
    });
    if let Ok(mut f) = cb.try_borrow_mut() {
        (f)();
    }
}

fn primary_lan_ipv4() -> Option<String> {
    if let Ok(socket) = UdpSocket::bind("0.0.0.0:0") {
        if socket.connect("8.8.8.8:80").is_ok() {
            if let Ok(addr) = socket.local_addr() {
                let ip = addr.ip();
                if !ip.is_loopback() && !ip.is_unspecified() {
                    return Some(ip.to_string());
                }
            }
        }
    }
    iphone_link_apple::wifi::local_ipv4_addresses()
        .into_iter()
        .find(|ip| !ip.starts_with("127.") && !ip.starts_with("169.254.") && ip != "0.0.0.0")
}

fn is_allowed_client_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            v4.is_loopback() || v4.is_private() || v4.is_link_local()
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                v4.is_loopback() || v4.is_private() || v4.is_link_local()
            } else {
                v6.is_loopback() || ((v6.segments()[0] & 0xfe00) == 0xfc00)
            }
        }
    }
}

fn handle_connection(mut stream: TcpStream, updates: &Sender<(String, SyncSender<bool>)>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let peer_allowed = stream
        .peer_addr()
        .map(|addr| is_allowed_client_ip(addr.ip()))
        .unwrap_or(false);
    let (status, body) = if !peer_allowed {
        (403, r#"{"ok":false,"error":"Forbidden peer address"}"#.to_string())
    } else {
        match read_request(&mut stream) {
            Ok(request) => handle_request(request, updates),
            Err(()) => (400, r#"{"ok":false,"error":"Invalid request"}"#.to_string()),
        }
    };
    let status_text = match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    };
    let response = format!(
        "HTTP/1.1 {status} {status_text}\r\n\
         Content-Type: application/json; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n\
         Access-Control-Allow-Headers: Content-Type\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

struct HttpRequest {
    method: String,
    target: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

fn read_request(stream: &mut TcpStream) -> Result<HttpRequest, ()> {
    let mut bytes = Vec::new();
    let mut chunk = [0; 2048];
    let header_end = loop {
        if let Some(index) = find_bytes(&bytes, b"\r\n\r\n") {
            break index;
        }
        if bytes.len() >= MAX_HEADER_BYTES {
            return Err(());
        }
        let read = stream.read(&mut chunk).map_err(|_| ())?;
        if read == 0 {
            return Err(());
        }
        bytes.extend_from_slice(&chunk[..read]);
    };
    if header_end > MAX_HEADER_BYTES {
        return Err(());
    }

    let header = std::str::from_utf8(&bytes[..header_end]).map_err(|_| ())?;
    let mut lines = header.split("\r\n");
    let mut request_line = lines.next().ok_or(())?.split_ascii_whitespace();
    let method = request_line.next().ok_or(())?.to_string();
    let target = request_line.next().ok_or(())?.to_string();
    if request_line.next().is_none() {
        return Err(());
    }

    let mut headers = HashMap::new();
    for line in lines {
        let (key, value) = line.split_once(':').ok_or(())?;
        headers.insert(key.trim().to_ascii_lowercase(), value.trim().to_string());
    }
    if headers
        .get("transfer-encoding")
        .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"))
    {
        return Err(());
    }
    let content_length = headers
        .get("content-length")
        .map(|value| value.parse::<usize>().map_err(|_| ()))
        .transpose()?
        .unwrap_or(0);
    if content_length > MAX_BODY_BYTES {
        return Err(());
    }

    let body_start = header_end + 4;
    let mut body = bytes.get(body_start..).ok_or(())?.to_vec();
    if body.len() > content_length {
        body.truncate(content_length);
    } else if body.len() < content_length {
        let current_len = body.len();
        body.resize(content_length, 0);
        stream
            .read_exact(&mut body[current_len..])
            .map_err(|_| ())?;
    }

    Ok(HttpRequest {
        method,
        target,
        headers,
        body,
    })
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn handle_request(
    request: HttpRequest,
    updates: &Sender<(String, SyncSender<bool>)>,
) -> (u16, String) {
    if request.method == "OPTIONS" {
        return (204, String::new());
    }
    let Some((path, query)) = request
        .target
        .split_once('?')
        .or_else(|| request.target.split_once('#').map(|(path, _)| (path, "")))
    else {
        if request.target.starts_with('/') {
            return route_request(&request, &request.target, "", updates);
        }
        return (
            400,
            r#"{"ok":false,"error":"Invalid request target"}"#.to_string(),
        );
    };
    route_request(&request, path, query, updates)
}

fn route_request(
    request: &HttpRequest,
    path: &str,
    query: &str,
    updates: &Sender<(String, SyncSender<bool>)>,
) -> (u16, String) {
    let raw_url = if request.method == "GET" && (path == "/c" || path.starts_with("/c/")) {
        extract_get_url(path, query)
    } else if request.method == "POST"
        && matches!(path, "/api/clipboard/push" | "/api/shortcut/push")
    {
        extract_post_url(&request.headers, &request.body)
    } else if request.method == "GET" || request.method == "POST" {
        return (404, r#"{"ok":false,"error":"Not found"}"#.to_string());
    } else {
        return (
            405,
            r#"{"ok":false,"error":"Method not allowed"}"#.to_string(),
        );
    };

    let Some(url) = raw_url.and_then(|candidate| normalize_iphone_url(&candidate)) else {
        return (
            400,
            r#"{"ok":false,"error":"Invalid or missing URL"}"#.to_string(),
        );
    };
    let (response_tx, response_rx) = mpsc::sync_channel(1);
    if updates.send((url.clone(), response_tx)).is_err() {
        return (
            503,
            r#"{"ok":false,"error":"Desktop clipboard is unavailable"}"#.to_string(),
        );
    }
    let copied = response_rx
        .recv_timeout(Duration::from_secs(2))
        .unwrap_or(false);
    let body = serde_json::json!({
        "ok": copied,
        "source": "ios_shortcut_digital",
        "url": url,
        "copied_to_clipboard": copied,
        "clipboardWritten": copied,
    })
    .to_string();
    (if copied { 200 } else { 503 }, body)
}

fn extract_get_url(path: &str, query: &str) -> Option<String> {
    if path == "/c" {
        return url::form_urlencoded::parse(query.as_bytes()).find_map(|(key, value)| {
            matches!(key.as_ref(), "u" | "url").then(|| value.into_owned())
        });
    }
    path.strip_prefix("/c/")
        .and_then(percent_decode_path_component)
}

fn extract_post_url(headers: &HashMap<String, String>, body: &[u8]) -> Option<String> {
    let content_type = headers
        .get("content-type")
        .map(|value| {
            value
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .unwrap_or_default();
    if content_type == "application/json" {
        let value: serde_json::Value = serde_json::from_slice(body).ok()?;
        return ["url", "u", "text"]
            .iter()
            .find_map(|key| value.get(key).and_then(serde_json::Value::as_str))
            .map(str::to_string);
    }
    if content_type == "application/x-www-form-urlencoded" {
        return url::form_urlencoded::parse(body).find_map(|(key, value)| {
            matches!(key.as_ref(), "u" | "url" | "text").then(|| value.into_owned())
        });
    }
    let text = std::str::from_utf8(body).ok()?.trim();
    if text.starts_with("http://") || text.starts_with("https://") {
        Some(text.to_string())
    } else {
        None
    }
}

fn percent_decode_path_component(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = *bytes.get(index + 1)?;
            let low = *bytes.get(index + 2)?;
            decoded.push((hex_value(high)? << 4) | hex_value(low)?);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn normalize_iphone_url(raw_url: &str) -> Option<String> {
    let mut candidate = raw_url.replace(r"\/", "/").trim().to_string();
    for _ in 0..2 {
        let lower = candidate.to_ascii_lowercase();
        if lower.starts_with("https%3a") || lower.starts_with("http%3a") {
            candidate = percent_decode_path_component(candidate.trim())?;
        } else {
            break;
        }
    }
    let candidate = candidate.trim();
    if candidate.is_empty()
        || candidate.len() > 2048
        || candidate.chars().any(char::is_whitespace)
        || candidate.chars().any(char::is_control)
    {
        return None;
    }
    let parsed = Url::parse(candidate).ok()?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.path() == "/"
    {
        return None;
    }
    let host = parsed.host_str()?;
    if !host.contains('.') || host.contains('=') {
        return None;
    }
    let tld = host.rsplit('.').next()?;
    if tld.len() < 2 || !tld.chars().all(|character| character.is_ascii_alphabetic()) {
        return None;
    }

    let lower_host = host.to_ascii_lowercase();
    let is_social_host = ["instagram.com", "threads.com", "threads.net"]
        .iter()
        .any(|domain| lower_host == *domain || lower_host.ends_with(&format!(".{domain}")));
    if is_social_host {
        let clean = crate::link_grabber::clean_and_validate_extracted_url(candidate, None)?;
        return crate::link_grabber::is_strict_https_social_url(&clean).then_some(clean);
    }
    Some(parsed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_http_and_https_share_urls() {
        assert_eq!(
            normalize_iphone_url("https://example.com/path?q=1").as_deref(),
            Some("https://example.com/path?q=1")
        );
        assert_eq!(
            normalize_iphone_url("http://example.org/shared").as_deref(),
            Some("http://example.org/shared")
        );
    }

    #[test]
    fn rejects_non_web_and_unsafe_urls() {
        for value in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "https://user@example.com/path",
            "https://example.com/",
            "https://localhost/path",
            "https://example.com/a b",
        ] {
            assert_eq!(normalize_iphone_url(value), None, "accepted {value}");
        }
    }

    #[test]
    fn accepts_validated_social_links_only() {
        assert_eq!(
            normalize_iphone_url("https://www.instagram.com/p/ABC12345678/").as_deref(),
            Some("https://www.instagram.com/p/ABC12345678/")
        );
        assert_eq!(
            normalize_iphone_url("https://www.instagram.com/some-profile/"),
            None
        );
    }

    #[test]
    fn extracts_urls_from_shortcut_requests() {
        assert_eq!(
            extract_get_url("/c", "u=https%3A%2F%2Fexample.com%2Fshared").as_deref(),
            Some("https://example.com/shared")
        );
        assert_eq!(
            normalize_iphone_url("https%3A%2F%2Fexample.com%2Fshared").as_deref(),
            Some("https://example.com/shared")
        );
        assert_eq!(
            extract_post_url(
                &HashMap::from([("content-type".to_string(), "application/json".to_string())]),
                br#"{"url":"https://example.org/share"}"#
            )
            .as_deref(),
            Some("https://example.org/share")
        );
        assert_eq!(
            percent_decode_path_component("https%3A%2F%2Fexample.com%2Fshare").as_deref(),
            Some("https://example.com/share")
        );
    }

    #[test]
    fn shortcut_post_writes_validated_url_to_the_clipboard_channel() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (updates_tx, updates_rx) = mpsc::channel();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            handle_connection(stream, &updates_tx);
        });

        let mut client = TcpStream::connect(address).unwrap();
        let body = br#"{"url":"https://example.com/shared"}"#;
        write!(
            client,
            "POST /api/clipboard/push HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .unwrap();
        client.write_all(body).unwrap();

        let (text, response) = updates_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(text, "https://example.com/shared");
        response.send(true).unwrap();

        let mut response_text = String::new();
        client.read_to_string(&mut response_text).unwrap();
        assert!(response_text.starts_with("HTTP/1.1 200 OK"));
        assert!(response_text.contains(r#""copied_to_clipboard":true"#));
        server.join().unwrap();
    }

    #[test]
    fn allows_only_loopback_and_private_lan_peers() {
        assert!(is_allowed_client_ip("127.0.0.1".parse().unwrap()));
        assert!(is_allowed_client_ip("192.168.1.42".parse().unwrap()));
        assert!(is_allowed_client_ip("10.0.0.5".parse().unwrap()));
        assert!(!is_allowed_client_ip("8.8.8.8".parse().unwrap()));
    }
}
