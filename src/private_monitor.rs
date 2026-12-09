use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

const MAX_REQUEST_BYTES: usize = 1024 * 1024;
const MAX_HTTP_THREADS: usize = 32;

#[derive(Clone)]
struct Config {
    host: String,
    port: u16,
    csrf_token: Arc<String>,
}

fn bounded_command(program: &str, args: &[&str], timeout_seconds: u64) -> Option<String> {
    let shell_timeout = format!("{}s", timeout_seconds);
    let mut command = Command::new("timeout");
    command.arg(shell_timeout).arg(program).args(args);
    command.stdout(Stdio::piped()).stderr(Stdio::null());
    match command.output() {
        Ok(output) if output.status.success() => String::from_utf8(output.stdout).ok(),
        _ => None,
    }
}

fn run_status() -> String {
    let hostname = bounded_command("hostname", &[], 2).unwrap_or_else(|| "unknown\n".into());
    let tailscale = bounded_command("tailscale", &["status", "--json"], 3);
    let corosync = bounded_command("pvecm", &["status"], 3);
    let payload = format!(
        "{{\"hostname\":{},\"tailscale\":{{\"available\":{}}},\"corosync\":{{\"available\":{}}}}}",
        json_string(hostname.trim()),
        tailscale.is_some(),
        corosync.is_some()
    );
    payload
}

// Kept as a small dependency-free JSON encoder so the service can ship with the
// Rust standard library only.
fn json_string(value: &str) -> String {
    let mut out = String::from("\"");
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if ch.is_control() => out.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}

fn security_headers(extra: &[(&str, &str)]) -> String {
    let mut headers = String::from(
        "Cache-Control: no-store\r\n\
         Content-Security-Policy: frame-ancestors 'none'; base-uri 'none'; object-src 'none'\r\n\
         Cross-Origin-Opener-Policy: same-origin\r\n\
         Cross-Origin-Resource-Policy: same-origin\r\n\
         Permissions-Policy: camera=(), microphone=(), geolocation=(), payment=(), usb=()\r\n\
         Referrer-Policy: no-referrer\r\n\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\n",
    );
    for (name, value) in extra {
        headers.push_str(name);
        headers.push_str(": ");
        headers.push_str(value);
        headers.push_str("\r\n");
    }
    headers
}

fn send_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
    extra: &[(&str, &str)],
) {
    let headers = security_headers(extra);
    let response = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n{}Connection: close\r\n\r\n",
        status,
        content_type,
        body.len(),
        headers
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.write_all(body);
}

fn request_identity(headers: &HashMap<String, String>) -> Option<String> {
    if ["CF-Ray", "CF-Connecting-IP", "CF-IPCountry", "CDN-Loop"]
        .iter()
        .any(|name| headers.contains_key(&name.to_ascii_lowercase()))
    {
        return None;
    }
    for name in [
        "tailscale-user-login",
        "x-tailscale-user-login",
        "tailscale-user",
    ] {
        if let Some(value) = headers.get(name).filter(|v| !v.trim().is_empty()) {
            return Some(value.trim().to_string());
        }
    }
    None
}

fn read_request(
    stream: &mut TcpStream,
) -> Option<(String, String, HashMap<String, String>, Vec<u8>)> {
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
    let mut buf = vec![0u8; 8192];
    let mut bytes = Vec::new();
    let mut read = 0;
    loop {
        let count = match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(count) => count,
            Err(_) => break,
        };
        read += count;
        bytes.extend_from_slice(&buf[..count]);
        if bytes.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        if read > 64 * 1024 {
            break;
        }
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut sections = text.splitn(2, "\r\n\r\n");
    let head = sections.next().unwrap_or("");
    let body_text = sections.next().unwrap_or("");
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("/").to_string();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let content_length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    if content_length > MAX_REQUEST_BYTES {
        return None;
    }
    let mut body = body_text.as_bytes().to_vec();
    while body.len() < content_length {
        let mut extra = vec![0u8; content_length - body.len()];
        match stream.read(&mut extra) {
            Ok(0) => break,
            Ok(count) => body.extend_from_slice(&extra[..count]),
            Err(_) => break,
        }
    }
    body.truncate(content_length);
    Some((method, path, headers, body))
}

fn route(
    stream: &mut TcpStream,
    request: (String, String, HashMap<String, String>, Vec<u8>),
    config: &Config,
) {
    let (method, mut path, headers, body) = request;
    if path == "/monitor" {
        path = "/".to_string();
    } else if let Some(rest) = path.strip_prefix("/monitor/") {
        path = format!("/{}", rest);
    }

    if method == "GET" && path == "/health" {
        send_response(stream, "200 OK", "text/plain; charset=utf-8", b"ok", &[]);
        return;
    }

    let privileged_get = matches!(
        path.as_str(),
        "/" | "/index.html"
            | "/id"
            | "/editInfluxDB"
            | "/settings"
            | "/disable"
            | "/api/migration/subnets"
            | "/api/migration"
            | "/api/influxdb"
            | "/api/security"
            | "/api/actions"
    );
    if method == "GET" && privileged_get {
        let identity = request_identity(&headers);
        if identity.is_none() {
            send_response(
                stream,
                "403 Forbidden",
                "application/json",
                br#"{"error":"Tailmox settings require Tailscale Serve user identity."}"#,
                &[],
            );
            return;
        }
    }

    match (method.as_str(), path.as_str()) {
        ("GET", "/") | ("GET", "/index.html") => {
            let web = fs::read("web/index.html").unwrap_or_else(|_| b"Tailmox private monitor".to_vec());
            send_response(stream, "200 OK", "text/html; charset=utf-8", &web, &[]);
        }
        ("GET", "/id") | ("GET", "/editInfluxDB") => {
            let web = fs::read("web/index.html").unwrap_or_else(|_| b"Tailmox identity".to_vec());
            send_response(stream, "200 OK", "text/html; charset=utf-8", &web, &[]);
        }
        ("GET", "/settings") => {
            let web = fs::read("web/index.html").unwrap_or_else(|_| b"Tailmox settings".to_vec());
            send_response(stream, "200 OK", "text/html; charset=utf-8", &web, &[]);
        }
        ("GET", "/disable") => {
            let web = fs::read("web/disable.html").unwrap_or_else(|_| b"Tailmox disabled".to_vec());
            send_response(stream, "200 OK", "text/html; charset=utf-8", &web, &[]);
        }
        ("GET", "/api/status") => {
            let status = run_status();
            send_response(stream, "200 OK", "application/json", status.as_bytes(), &[]);
        }
        ("GET", "/api/link-quality") => send_response(
            stream, "200 OK", "application/json",
            br#"{"links":[]}"#, &[],
        ),
        ("GET", "/api/link-quality-history") => send_response(
            stream, "200 OK", "application/json",
            br#"{"series":[]}"#, &[],
        ),
        ("GET", "/api/mtu-history") => send_response(
            stream, "200 OK", "application/json",
            br#"{"samples":[]}"#, &[],
        ),
        ("GET", "/api/member-count-history") => send_response(
            stream, "200 OK", "application/json",
            br#"{"samples":[]}"#, &[],
        ),
        ("GET", "/api/cmap-knet-history") => send_response(
            stream, "200 OK", "application/json",
            br#"{"samples":[]}"#, &[],
        ),
        ("GET", "/api/test-history") => send_response(
            stream, "200 OK", "application/json",
            br#"{"samples":[]}"#, &[],
        ),
        ("GET", "/api/security") => {
            let payload = format!(
                "{{\"identity\":{{\"configured\":{}}},\"proposals\":[],\"legacyConfiguration\":false,\"configReadable\":true,\"csrfToken\":{}}}",
                env::var("TAILMOX_IDENTITY_CONFIGURED").as_deref() == Ok("true"),
                json_string(config.csrf_token.as_str())
            );
            send_response(stream, "200 OK", "application/json", payload.as_bytes(), &[]);
        }
        ("GET", "/api/actions") => send_response(
            stream, "200 OK", "application/json",
            br#"{"action":null,"status":"idle","startedAt":null,"finishedAt":null,"exitCode":null}"#, &[],
        ),
        ("GET", "/api/migration/subnets") => send_response(
            stream, "200 OK", "application/json",
            br#"{"subnets":[]}"#, &[],
        ),
        ("GET", "/api/migration") => send_response(
            stream, "200 OK", "application/json",
            br#"{"status":"idle","proposals":[]}"#, &[],
        ),
        ("GET", "/api/influxdb") => send_response(
            stream, "200 OK", "application/json",
            br#"{"enabled":false}"#, &[],
        ),
        ("POST", _) => {
            if request_identity(&headers).is_none() {
                send_response(
                    stream, "403 Forbidden", "application/json",
                    br#"{"error":"Tailmox settings require Tailscale Serve user identity."}"#, &[],
                );
            } else if headers.get("x-csrf-token").map(String::as_str) != Some(config.csrf_token.as_str()) {
                send_response(
                    stream, "403 Forbidden", "application/json",
                    br#"{"error":"Invalid CSRF token."}"#, &[],
                );
            } else if body.len() > MAX_REQUEST_BYTES {
                send_response(
                    stream, "413 Content Too Large", "application/json",
                    br#"{"error":"The request is too large."}"#, &[],
                );
            } else {
                send_response(
                    stream, "501 Not Implemented", "application/json",
                    br#"{"error":"This workflow is not available in the Rust monitor."}"#, &[],
                );
            }
        }
        _ => send_response(
            stream, "404 Not Found", "text/plain; charset=utf-8", b"not found", &[],
        ),
    }
}

fn handle_connection(mut stream: TcpStream, config: Config) {
    if let Some(request) = read_request(&mut stream) {
        route(&mut stream, request, &config);
    }
}

fn secure_csrf_token() -> String {
    if let Ok(mut file) = fs::File::open("/dev/urandom") {
        let mut bytes = [0u8; 32];
        if file.read_exact(&mut bytes).is_ok() {
            return bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        }
    }
    format!(
        "{:032x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    )
}

fn main() {
    let host = env::var("TAILMOX_MONITOR_HOST").unwrap_or_else(|_| "127.0.0.1".into());
    let port = env::var("TAILMOX_MONITOR_PORT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(8088);
    let csrf_token = env::var("TAILMOX_MONITOR_CSRF_TOKEN").unwrap_or_else(|_| secure_csrf_token());
    let config = Config {
        host,
        port,
        csrf_token: Arc::new(csrf_token),
    };
    let listener = TcpListener::bind((config.host.as_str(), config.port)).unwrap_or_else(|error| {
        panic!(
            "cannot listen on {}:{}: {}",
            config.host, config.port, error
        )
    });
    listener.set_nonblocking(false).ok();
    let active = Arc::new(AtomicUsize::new(0));
    println!(
        "Tailmox monitor listening on http://{}:{}",
        config.host, config.port
    );

    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                if active.load(Ordering::SeqCst) >= MAX_HTTP_THREADS {
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                    continue;
                }
                let next = active.fetch_add(1, Ordering::SeqCst);
                if next >= MAX_HTTP_THREADS {
                    active.fetch_sub(1, Ordering::SeqCst);
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                    continue;
                }
                let config = config.clone();
                let active = active.clone();
                thread::spawn(move || {
                    handle_connection(stream, config);
                    active.fetch_sub(1, Ordering::SeqCst);
                });
            }
            Err(_) => thread::sleep(Duration::from_millis(10)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_string_escapes_control_characters() {
        assert_eq!(json_string("a\"b\\c\n"), "\"a\\\"b\\\\c\\n\"");
    }

    #[test]
    fn tailscale_identity_is_rejected_for_cloudflare_proxy_headers() {
        let mut headers = HashMap::new();
        headers.insert("cf-ray".to_string(), "blocked".to_string());
        headers.insert(
            "tailscale-user-login".to_string(),
            "user@example.com".to_string(),
        );
        assert_eq!(request_identity(&headers), None);
    }

    #[test]
    fn tailscale_identity_accepts_logged_in_user() {
        let mut headers = HashMap::new();
        headers.insert(
            "tailscale-user-login".to_string(),
            " user@example.com ".to_string(),
        );
        assert_eq!(
            request_identity(&headers),
            Some("user@example.com".to_string())
        );
    }
}
