use libc::O_NOFOLLOW;
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::OpenOptionsExt;
use std::sync::mpsc::sync_channel;
use std::sync::Arc;
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_STATIC_ASSET_BYTES: u64 = 1024 * 1024;

fn env_usize(name: &str, default: usize, minimum: usize, maximum: usize) -> usize {
    env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
        .clamp(minimum, maximum)
}

fn env_string_set(name: &str, default: &str) -> HashSet<String> {
    env::var(name)
        .unwrap_or_else(|_| default.to_string())
        .split(',')
        .filter_map(|value| {
            let value = value.trim();
            (!value.is_empty()).then(|| value.to_lowercase())
        })
        .collect()
}

fn security_headers(analytics: bool) -> &'static str {
    if analytics {
        "Content-Security-Policy: default-src 'none'; script-src 'self' https://www.googletagmanager.com; style-src 'self'; connect-src 'self' https://www.google-analytics.com https://region1.google-analytics.com; img-src 'self' https://www.google-analytics.com; base-uri 'none'; form-action 'none'; frame-ancestors 'none'; object-src 'none'; frame-src 'none'\r\n"
    } else {
        "Content-Security-Policy: default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'; object-src 'none'; frame-src 'none'\r\n"
    }
}

fn ga_measurement_id() -> Result<String, String> {
    let value = env::var("TAILMOX_GA_MEASUREMENT_ID").unwrap_or_default();
    if value.is_empty() {
        return Ok(String::new());
    }
    if value.len() <= 32
        && value.starts_with("G-")
        && value[2..]
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
    {
        Ok(value)
    } else {
        Err("TAILMOX_GA_MEASUREMENT_ID must be a GA4 measurement ID such as G-ABC123".into())
    }
}

fn normalized_host(value: &str) -> Option<String> {
    let value = value.trim().to_lowercase();
    if value.is_empty() || value.len() > 255 || value.chars().any(char::is_whitespace) {
        return None;
    }
    if value.starts_with('[') {
        let closing = value.find(']')?;
        let host = &value[1..closing];
        let suffix = &value[closing + 1..];
        if !suffix.is_empty()
            && (!suffix.starts_with(':') || !suffix[1..].chars().all(|c| c.is_ascii_digit()))
        {
            return None;
        }
        return host
            .parse::<std::net::IpAddr>()
            .ok()
            .map(|ip| ip.to_string());
    }
    if value.matches(':').count() > 1 {
        return None;
    }
    let mut host = value.as_str();
    if let Some((before, port)) = value.rsplit_once(':') {
        if port.chars().all(|c| c.is_ascii_digit()) {
            host = before;
        } else if value.contains(':') {
            return None;
        }
    }
    let host = host.trim_end_matches('.');
    if host.is_empty()
        || !host.as_bytes()[0].is_ascii_alphanumeric()
        || !host
            .as_bytes()
            .last()
            .is_some_and(u8::is_ascii_alphanumeric)
        || !host
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '-')
    {
        return None;
    }
    Some(host.to_string())
}

fn exact_object(value: &Value, keys: &[&str]) -> bool {
    if let Value::Object(map) = value {
        map.len() == keys.len() && keys.iter().all(|key| map.contains_key(*key))
    } else {
        false
    }
}

fn bounded_number(value: &Value, integer: bool) -> bool {
    match value {
        Value::Number(number) => {
            if integer && !number.is_i64() && !number.is_u64() {
                return false;
            }
            if let Some(value) = number.as_f64() {
                value.is_finite() && value.abs() <= 1_000_000_000_000.0
            } else {
                false
            }
        }
        _ => false,
    }
}

fn valid_public_string(value: &Value, maximum: usize) -> bool {
    value.as_str().is_some_and(|value| {
        !value.is_empty() && value.len() <= maximum && value.chars().all(|c| !c.is_control())
    })
}

fn valid_public_hostname(value: &Value) -> bool {
    let Some(value) = value.as_str() else {
        return false;
    };
    if value.len() > 160
        || value.is_empty()
        || !value
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        || !value
            .chars()
            .last()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        || value.parse::<std::net::IpAddr>().is_ok()
    {
        return false;
    }
    true
}

fn validate_graphs(value: &Value) -> bool {
    let graph_fields = ["mtu", "members", "linkQuality", "cmapKnet", "tests"];
    let Value::Object(graphs) = value else {
        return false;
    };
    if graphs.len() != graph_fields.len()
        || !graph_fields.iter().all(|key| graphs.contains_key(*key))
    {
        return false;
    }
    for graph_name in graph_fields {
        let graph = &graphs[graph_name];
        if !exact_object(graph, &["series"]) {
            return false;
        }
        let Some(series) = graph["series"].as_array() else {
            return false;
        };
        if series.len() > 64 {
            return false;
        }
        for item in series {
            let Value::Object(map) = item else {
                return false;
            };
            if !map.contains_key("name") || !map.contains_key("samples") {
                return false;
            }
            if map.len() > 4 {
                return false;
            }
            if !valid_public_string(&item["name"], 160) {
                return false;
            }
            let Some(samples) = map["samples"].as_array() else {
                return false;
            };
            if samples.len() > 120 {
                return false;
            }
            for sample in samples {
                let Value::Object(sample_map) = sample else {
                    return false;
                };
                if !sample_map.contains_key("timestamp") {
                    return false;
                }
                if !bounded_number(&sample["timestamp"], false) {
                    return false;
                }
                for (key, number) in sample_map {
                    if key != "timestamp" {
                        if key == "automatic" || key == "quorate" {
                            if !number.is_boolean() {
                                return false;
                            }
                        } else if !bounded_number(number, false) {
                            return false;
                        }
                    }
                }
            }
        }
    }
    true
}

fn validate_snapshot(snapshot: &Value, now: u64, maximum_age: u64) -> bool {
    let top = [
        "schemaVersion",
        "generatedAt",
        "monitorHostname",
        "overall",
        "services",
        "cluster",
        "links",
        "linkQualityDetails",
        "web",
        "metrics",
        "history",
        "graphs",
    ];
    if !exact_object(snapshot, &top) || snapshot["schemaVersion"].as_u64() != Some(5) {
        return false;
    }
    let Some(generated) = snapshot["generatedAt"].as_u64() else {
        return false;
    };
    if generated == 0
        || generated > now.saturating_add(30)
        || now.saturating_sub(generated) > maximum_age
    {
        return false;
    }
    if !snapshot["monitorHostname"].is_null()
        && !valid_public_hostname(&snapshot["monitorHostname"])
    {
        return false;
    }
    if !matches!(
        snapshot["overall"].as_str(),
        Some("healthy" | "attention" | "unknown")
    ) {
        return false;
    }
    for (key, fields) in [
        ("services", &["corosync", "proxmoxCluster", "tailscale"][..]),
        (
            "cluster",
            &[
                "quorate",
                "activeMembers",
                "configuredMembers",
                "offlineMembers",
            ][..],
        ),
        ("links", &["healthy", "degraded", "offline", "unknown"][..]),
        ("web", &["online", "total"][..]),
        ("metrics", &["configured", "online"][..]),
    ] {
        if !exact_object(&snapshot[key], fields) {
            return false;
        }
    }
    let services = &snapshot["services"];
    if !["corosync", "proxmoxCluster", "tailscale"]
        .iter()
        .all(|key| services[*key].is_boolean())
    {
        return false;
    }
    if !snapshot["cluster"]["quorate"].is_boolean()
        || !snapshot["metrics"]["configured"].is_boolean()
        || !(snapshot["metrics"]["online"].is_null() || snapshot["metrics"]["online"].is_boolean())
    {
        return false;
    }
    for key in ["activeMembers", "configuredMembers", "offlineMembers"] {
        if !bounded_number(&snapshot["cluster"][key], true)
            || snapshot["cluster"][key]
                .as_i64()
                .is_some_and(|value| value < 0)
        {
            return false;
        }
    }
    for section in ["links", "web"] {
        let Value::Object(map) = &snapshot[section] else {
            return false;
        };
        for value in map.values() {
            if !bounded_number(value, true) || value.as_i64().is_some_and(|value| value < 0) {
                return false;
            }
        }
    }
    let Some(history) = snapshot["history"].as_array() else {
        return false;
    };
    if history.len() > 120 {
        return false;
    }
    let history_fields = [
        "timestamp",
        "activeMembers",
        "configuredMembers",
        "healthyLinks",
        "degradedLinks",
        "offlineLinks",
        "webOnline",
        "webTotal",
    ];
    for sample in history {
        if !exact_object(sample, &history_fields) {
            return false;
        }
        for value in sample.as_object().expect("exact object").values() {
            if !bounded_number(value, false) {
                return false;
            }
        }
    }
    let Some(details) = snapshot["linkQualityDetails"].as_array() else {
        return false;
    };
    if details.len() > 64 {
        return false;
    }
    for detail in details {
        let Value::Object(map) = detail else {
            return false;
        };
        if !map.contains_key("hostname") {
            return false;
        }
        if map["hostname"].as_str() != Some("unknown peer")
            && !valid_public_hostname(&map["hostname"])
        {
            return false;
        }
        for key in ["status", "quality"] {
            if map.contains_key(key) && !valid_public_string(&map[key], 32) {
                return false;
            }
        }
    }
    validate_graphs(&snapshot["graphs"])
}

fn read_regular_file(path: &std::path::Path, maximum: u64) -> Result<Vec<u8>, String> {
    let metadata = fs::symlink_metadata(path).map_err(|_| "invalid file".to_string())?;
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() > maximum {
        return Err("invalid file".into());
    }
    let mut options = OpenOptions::new();
    options.read(true).custom_flags(O_NOFOLLOW);
    let mut file = options.open(path).map_err(|_| "invalid file".to_string())?;
    let metadata = file.metadata().map_err(|_| "invalid file".to_string())?;
    if !metadata.is_file() || metadata.len() > maximum {
        return Err("invalid file".into());
    }
    let mut body = Vec::new();
    std::io::Read::by_ref(&mut file)
        .take(maximum + 1)
        .read_to_end(&mut body)
        .map_err(|_| "read failed".to_string())?;
    if body.len() as u64 > maximum {
        return Err("file too large".into());
    }
    Ok(body)
}

fn send_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
    cache: &str,
    analytics: bool,
    head: bool,
) {
    let mut headers = format!(
        "HTTP/1.1 {status} {reason}\r\nServer: Tailmox\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: {cache}\r\n",
        body.len()
    );
    headers.push_str(security_headers(analytics));
    headers.push_str("Cross-Origin-Opener-Policy: same-origin\r\n");
    headers.push_str("Cross-Origin-Resource-Policy: same-origin\r\n");
    headers.push_str(
        "Permissions-Policy: camera=(), microphone=(), geolocation=(), payment=(), usb=()\r\n",
    );
    headers.push_str("Referrer-Policy: no-referrer\r\n");
    headers.push_str("Strict-Transport-Security: max-age=31536000\r\n");
    headers.push_str("X-Content-Type-Options: nosniff\r\n");
    headers.push_str("X-Frame-Options: DENY\r\nConnection: close\r\n\r\n");
    let _ = stream.write_all(headers.as_bytes());
    if !head {
        let _ = stream.write_all(body);
    }
}

fn host_allowed(headers: &Map<String, Value>, allowed: &HashSet<String>) -> bool {
    let host_values = headers
        .iter()
        .filter(|(key, _)| key.eq_ignore_ascii_case("host"))
        .count();
    if host_values != 1 {
        return false;
    }
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("host"))
        .and_then(|(_, value)| value.as_str())
        .and_then(normalized_host)
        .is_some_and(|host| allowed.contains(&host))
}

fn handle(
    mut stream: TcpStream,
    allowed: Arc<HashSet<String>>,
    ga_id: Arc<String>,
    snapshot_file: Arc<String>,
    max_age: u64,
    max_snapshot: u64,
) {
    let timeout = std::time::Duration::from_secs(env_usize(
        "TAILMOX_PUBLIC_REQUEST_TIMEOUT_SECONDS",
        10,
        1,
        60,
    ) as u64);
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let mut reader = BufReader::new(&mut stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).is_err() {
        return;
    }
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() != 3 {
        send_response(
            &mut stream,
            400,
            "Bad Request",
            "text/plain; charset=utf-8",
            b"bad request\n",
            "no-store",
            !ga_id.is_empty(),
            false,
        );
        return;
    }
    let method = parts[0];
    let path = parts[1].split('?').next().unwrap_or(parts[1]);
    let mut headers = Map::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() || line == "\r\n" || line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(
                name.trim().to_ascii_lowercase(),
                Value::String(value.trim().to_string()),
            );
        }
    }
    if !host_allowed(&headers, &allowed) {
        send_response(
            &mut stream,
            421,
            "Misdirected Request",
            "text/plain; charset=utf-8",
            b"misdirected request\n",
            "no-store",
            !ga_id.is_empty(),
            method == "HEAD",
        );
        return;
    }
    if !matches!(method, "GET" | "HEAD") {
        send_response(
            &mut stream,
            405,
            "Method Not Allowed",
            "text/plain; charset=utf-8",
            b"method not allowed\n",
            "no-store",
            !ga_id.is_empty(),
            method == "HEAD",
        );
        return;
    }
    match path {
        "/" | "/index.html" => {
            let Ok(body) = fs::read_to_string("web/public-monitor/index.html")
                .or_else(|_| fs::read_to_string("/opt/tailmox/web/public-monitor/index.html"))
            else {
                send_response(
                    &mut stream,
                    503,
                    "Service Unavailable",
                    "text/plain; charset=utf-8",
                    b"status page unavailable\n",
                    "no-store",
                    false,
                    method == "HEAD",
                );
                return;
            };
            let body = if ga_id.is_empty() {
                body.replace("<!-- __GOOGLE_ANALYTICS__ -->", "")
            } else {
                body.replace("<!-- __GOOGLE_ANALYTICS__ -->", &format!(
                    "<script async src=\"https://www.googletagmanager.com/gtag/js?id={}\"></script>\n  <script src=\"/google-analytics.js\" defer></script>",
                    ga_id
                ))
            };
            send_response(
                &mut stream,
                200,
                "OK",
                "text/html; charset=utf-8",
                body.as_bytes(),
                "no-store",
                !ga_id.is_empty(),
                method == "HEAD",
            );
        }
        "/public-monitor.css" => serve_asset(
            &mut stream,
            "web/public-monitor/public-monitor.css",
            "/opt/tailmox/web/public-monitor/public-monitor.css",
            "text/css; charset=utf-8",
            "public, max-age=86400",
            ga_id.as_ref(),
            method,
        ),
        "/public-monitor.js" => serve_asset(
            &mut stream,
            "web/public-monitor/public-monitor.js",
            "/opt/tailmox/web/public-monitor/public-monitor.js",
            "text/javascript; charset=utf-8",
            "public, max-age=86400",
            ga_id.as_ref(),
            method,
        ),
        "/google-analytics.js" if !ga_id.is_empty() => {
            let body = format!("window.dataLayer=window.dataLayer||[];function gtag(){{dataLayer.push(arguments)}}gtag('js',new Date());gtag('config',{},{{'anonymize_ip':true}});\n", serde_json::to_string(ga_id.as_ref()).expect("valid string"));
            send_response(
                &mut stream,
                200,
                "OK",
                "text/javascript; charset=utf-8",
                body.as_bytes(),
                "public, max-age=300",
                true,
                method == "HEAD",
            );
        }
        "/snapshot.json" => {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()
                .map(|d| d.as_secs())
                .unwrap_or(0);
            match read_regular_file(std::path::Path::new(snapshot_file.as_ref()), max_snapshot) {
                Ok(raw) => match serde_json::from_slice::<Value>(&raw) {
                    Ok(snapshot) if validate_snapshot(&snapshot, now, max_age) => send_response(
                        &mut stream,
                        200,
                        "OK",
                        "application/json; charset=utf-8",
                        &raw,
                        "public, max-age=5, s-maxage=10, stale-if-error=30",
                        !ga_id.is_empty(),
                        method == "HEAD",
                    ),
                    _ => send_response(
                        &mut stream,
                        503,
                        "Service Unavailable",
                        "text/plain; charset=utf-8",
                        b"status temporarily unavailable\n",
                        "no-store",
                        !ga_id.is_empty(),
                        method == "HEAD",
                    ),
                },
                Err(_) => send_response(
                    &mut stream,
                    503,
                    "Service Unavailable",
                    "text/plain; charset=utf-8",
                    b"status temporarily unavailable\n",
                    "no-store",
                    !ga_id.is_empty(),
                    method == "HEAD",
                ),
            }
        }
        _ => send_response(
            &mut stream,
            404,
            "Not Found",
            "text/plain; charset=utf-8",
            b"not found\n",
            "no-store",
            !ga_id.is_empty(),
            method == "HEAD",
        ),
    }
}

fn serve_asset(
    stream: &mut TcpStream,
    relative: &str,
    absolute: &str,
    content_type: &str,
    cache: &str,
    ga_id: &str,
    method: &str,
) {
    match fs::read(relative)
        .or_else(|_| fs::read(absolute))
        .and_then(|body| {
            if body.len() as u64 > MAX_STATIC_ASSET_BYTES {
                Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "too large",
                ))
            } else {
                Ok(body)
            }
        }) {
        Ok(body) => send_response(
            stream,
            200,
            "OK",
            content_type,
            &body,
            cache,
            !ga_id.is_empty(),
            method == "HEAD",
        ),
        Err(_) => send_response(
            stream,
            503,
            "Service Unavailable",
            "text/plain; charset=utf-8",
            b"status page unavailable\n",
            "no-store",
            !ga_id.is_empty(),
            method == "HEAD",
        ),
    }
}

fn main() -> Result<(), String> {
    let ga_id = Arc::new(ga_measurement_id()?);
    let host = env::var("TAILMOX_PUBLIC_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
    let port: u16 = env::var("TAILMOX_PUBLIC_PORT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(8089);
    let allowed = Arc::new(env_string_set(
        "TAILMOX_PUBLIC_ALLOWED_HOSTS",
        "tailmox.com,localhost,127.0.0.1",
    ));
    let snapshot_file = Arc::new(
        env::var("TAILMOX_PUBLIC_SNAPSHOT_FILE")
            .unwrap_or_else(|_| "/run/tailmox-public-monitor/status.json".to_string()),
    );
    let max_age = env_usize("TAILMOX_PUBLIC_MAX_SNAPSHOT_AGE_SECONDS", 120, 30, 86400) as u64;
    let max_snapshot = env_usize(
        "TAILMOX_PUBLIC_MAX_SNAPSHOT_BYTES",
        2 * 1024 * 1024,
        64 * 1024,
        2 * 1024 * 1024,
    ) as u64;
    let thread_count = env_usize("TAILMOX_PUBLIC_MAX_HTTP_THREADS", 32, 1, 128);
    let (sender, receiver) = sync_channel(thread_count);
    let receiver = Arc::new(std::sync::Mutex::new(receiver));
    for _ in 0..thread_count {
        let receiver = receiver.clone();
        let allowed = allowed.clone();
        let ga_id = ga_id.clone();
        let snapshot_file = snapshot_file.clone();
        thread::spawn(move || loop {
            let stream = match receiver.lock() {
                Ok(guard) => guard.recv().ok(),
                Err(_) => None,
            };
            let Some(stream) = stream else { break };
            handle(
                stream,
                allowed.clone(),
                ga_id.clone(),
                snapshot_file.clone(),
                max_age,
                max_snapshot,
            );
        });
    }
    let listener = TcpListener::bind((host.as_str(), port))
        .map_err(|error| format!("failed to bind {host}:{port}: {error}"))?;
    println!("Tailmox public monitor listening on http://{host}:{port}");
    for stream in listener.incoming().flatten() {
        if sender.try_send(stream).is_err() {
            continue;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn host_normalization_rejects_malformed_and_ip_values() {
        assert_eq!(
            normalized_host("tailmox.com:8089").as_deref(),
            Some("tailmox.com")
        );
        assert_eq!(
            normalized_host("evil.example").as_deref(),
            Some("evil.example")
        );
        assert_eq!(normalized_host("tailmox.com:bad"), None);
        assert_eq!(normalized_host("[::1]:8089").as_deref(), Some("::1"));
        assert!(normalized_host("node\nforged").is_none());
    }

    #[test]
    fn snapshot_validation_is_fail_closed() {
        let now = 2_000u64;
        let snapshot = json!({
            "schemaVersion": 5,
            "generatedAt": 1_950,
            "monitorHostname": "node-a",
            "overall": "healthy",
            "services": {"corosync": true, "proxmoxCluster": true, "tailscale": true},
            "cluster": {"quorate": true, "activeMembers": 3, "configuredMembers": 3, "offlineMembers": 0},
            "links": {"healthy": 2, "degraded": 0, "offline": 0, "unknown": 0},
            "linkQualityDetails": [],
            "web": {"online": 1, "total": 1},
            "metrics": {"configured": true, "online": true},
            "history": [],
            "graphs": {
                "mtu": {"series": []},
                "members": {"series": []},
                "linkQuality": {"series": []},
                "cmapKnet": {"series": []},
                "tests": {"series": []}
            }
        });
        assert!(validate_snapshot(&snapshot, now, 120));
        let mut stale = snapshot.clone();
        stale["generatedAt"] = json!(1_800);
        assert!(!validate_snapshot(&stale, now, 120));
        let mut unknown = snapshot.clone();
        unknown["unexpected"] = json!("secret");
        assert!(!validate_snapshot(&unknown, now, 120));
    }

    #[test]
    fn snapshot_rejects_ip_monitor_hostname() {
        let mut snapshot = json!({
            "schemaVersion": 5, "generatedAt": 1950, "monitorHostname": "100.64.0.1",
            "overall": "healthy",
            "services": {"corosync": true, "proxmoxCluster": true, "tailscale": true},
            "cluster": {"quorate": true, "activeMembers": 1, "configuredMembers": 1, "offlineMembers": 0},
            "links": {"healthy": 0, "degraded": 0, "offline": 0, "unknown": 0},
            "linkQualityDetails": [],
            "web": {"online": 0, "total": 0}, "metrics": {"configured": false, "online": null},
            "history": [],
            "graphs": {"mtu":{"series":[]}, "members":{"series":[]}, "linkQuality":{"series":[]}, "cmapKnet":{"series":[]}, "tests":{"series":[]}}
        });
        assert!(!validate_snapshot(&snapshot, 2000, 120));
        snapshot["monitorHostname"] = json!(null);
        assert!(validate_snapshot(&snapshot, 2000, 120));
    }
}
