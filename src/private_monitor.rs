use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream, ToSocketAddrs};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_REQUEST_BYTES: usize = 1024 * 1024;
const MAX_COMMAND_OUTPUT_BYTES: usize = 256 * 1024;
const MAX_HTTP_THREADS: usize = 32;
const MAX_CONFIGURED_NODES: usize = 64;
const MAX_MIGRATION_OUTPUT_BYTES: usize = 100_000;
const MIGRATION_PROMPT: &str = "Type DISABLE to apply this dry-run plan: ";
const LINK_QUALITY_TTL_SECONDS: i64 = 30;
const LINK_QUALITY_HISTORY_LIMIT: usize = 120;

struct LinkQualityState {
    generated_at: i64,
    links: Vec<Value>,
    history: Vec<(String, Vec<Value>)>,
}

static LINK_QUALITY_STATE: Mutex<LinkQualityState> = Mutex::new(LinkQualityState {
    generated_at: 0,
    links: Vec::new(),
    history: Vec::new(),
});
static MTU_HISTORY: Mutex<Vec<Value>> = Mutex::new(Vec::new());
static MEMBER_COUNT_HISTORY: Mutex<Vec<Value>> = Mutex::new(Vec::new());
static TAILMOX_UPDATE_STATE: Mutex<UpdateState> = Mutex::new(UpdateState {
    checked_at: 0,
    available: false,
    error: None,
});
static INFLUX_EXPORT_STATE: Mutex<InfluxExportState> = Mutex::new(InfluxExportState {
    last_write_at: None,
    last_error: None,
});
static PUBLIC_SNAPSHOT_HISTORY: Mutex<Vec<Value>> = Mutex::new(Vec::new());

const PUBLIC_SNAPSHOT_HISTORY_LIMIT: usize = 120;
const PUBLIC_MAX_NUMBER: f64 = 1_000_000_000_000.0;

struct UpdateState {
    checked_at: i64,
    available: bool,
    error: Option<String>,
}

struct InfluxExportState {
    last_write_at: Option<i64>,
    last_error: Option<String>,
}

type InfluxHistoryGroups = BTreeMap<(String, String, String), BTreeMap<i64, Map<String, Value>>>;

struct InfluxConfig {
    url: String,
    token: String,
    org: String,
    bucket: String,
}

impl InfluxConfig {
    fn enabled(&self) -> bool {
        !self.url.is_empty()
            && !self.token.is_empty()
            && !self.org.is_empty()
            && !self.bucket.is_empty()
            && valid_http_url(&self.url)
    }
}

#[derive(Clone)]
struct Config {
    host: String,
    port: u16,
    csrf_token: Arc<String>,
    migration: Arc<MigrationControl>,
    actions: Arc<ActionControl>,
    workflow_gate: Arc<Mutex<()>>,
    config_gate: Arc<Mutex<()>>,
}

struct MigrationControl {
    state: Mutex<MigrationState>,
}

struct MigrationState {
    owner: Option<String>,
    status: String,
    output: String,
    token: Option<String>,
    cidr: Option<String>,
    keep_tailscale: Option<bool>,
    exit_code: Option<i32>,
    process: Option<std::process::Child>,
}

struct ActionControl {
    state: Mutex<ActionState>,
}

struct ActionState {
    action: Option<String>,
    status: String,
    started_at: Option<i64>,
    finished_at: Option<i64>,
    exit_code: Option<i32>,
    output: String,
}

impl ActionControl {
    fn new() -> Self {
        Self {
            state: Mutex::new(ActionState {
                action: None,
                status: "idle".to_string(),
                started_at: None,
                finished_at: None,
                exit_code: None,
                output: "No Tailmox workflow has run from this page yet.".to_string(),
            }),
        }
    }

    fn is_running(&self) -> bool {
        self.state
            .lock()
            .map(|state| state.status == "running")
            .unwrap_or(true)
    }

    fn snapshot(&self) -> Value {
        match self.state.lock() {
            Ok(state) => json!({
                "action": state.action,
                "status": state.status,
                "startedAt": state.started_at,
                "finishedAt": state.finished_at,
                "exitCode": state.exit_code,
                "output": state.output,
            }),
            Err(_) => json!({
                "action": null,
                "status": "error",
                "startedAt": null,
                "finishedAt": null,
                "exitCode": null,
                "output": "Workflow state is unavailable.",
            }),
        }
    }

    fn start(
        self: &Arc<Self>,
        action: &str,
        payload: &Value,
        workflow_gate: &Mutex<()>,
        migration: &MigrationControl,
    ) -> Result<Value, (u16, String)> {
        const ACTIONS: &[&str] = &[
            "test",
            "backup-create",
            "stage",
            "analytics-install",
            "analytics-restart",
            "analytics-uninstall",
            "redeploy",
        ];
        if !ACTIONS.contains(&action) {
            return Err((400, "Unknown Tailmox workflow.".to_string()));
        }
        let auth_key = if action == "stage" {
            let value = payload
                .get("authKey")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if value.len() > 4096 {
                return Err((400, "The staging auth key is too long.".to_string()));
            }
            if value.is_empty() {
                env::var("TAILMOX_AUTH_KEY").ok()
            } else {
                Some(value.to_string())
            }
        } else {
            None
        };
        let _gate = workflow_gate
            .lock()
            .map_err(|_| (500, "Workflow state is unavailable.".to_string()))?;
        if migration.is_busy() || self.is_running() {
            return Err((
                409,
                "Another Tailmox workflow is already running.".to_string(),
            ));
        }
        {
            let mut state = self
                .state
                .lock()
                .map_err(|_| (500, "Workflow state is unavailable.".to_string()))?;
            state.action = Some(action.to_string());
            state.status = "running".to_string();
            state.started_at = Some(current_timestamp());
            state.finished_at = None;
            state.exit_code = None;
            state.output = "Workflow started. Waiting for output...".to_string();
        }
        let control = Arc::clone(self);
        let action = action.to_string();
        thread::spawn(move || {
            let output = run_action(&action, auth_key.as_deref());
            if let Ok(mut state) = control.state.lock() {
                state.status = if output.0 == Some(0) && !output.2 {
                    "succeeded".to_string()
                } else {
                    "failed".to_string()
                };
                state.finished_at = Some(current_timestamp());
                state.exit_code = if output.2 { Some(124) } else { output.0 };
                state.output = tail_text(&output.1, MAX_MIGRATION_OUTPUT_BYTES);
            }
        });
        Ok(self.snapshot())
    }
}

impl MigrationControl {
    fn is_busy(&self) -> bool {
        self.state
            .lock()
            .map(|state| {
                matches!(
                    state.status.as_str(),
                    "running" | "awaiting_confirmation" | "applying"
                ) || state.process.is_some()
            })
            .unwrap_or(true)
    }
}

impl MigrationControl {
    fn new() -> Self {
        Self {
            state: Mutex::new(MigrationState {
                owner: None,
                status: "idle".to_string(),
                output: String::new(),
                token: None,
                cidr: None,
                keep_tailscale: None,
                exit_code: None,
                process: None,
            }),
        }
    }

    fn snapshot(&self, owner: &str) -> Result<Value, &'static str> {
        let state = self
            .state
            .lock()
            .map_err(|_| "Migration state is unavailable.")?;
        if state
            .owner
            .as_deref()
            .map_or(false, |current| current != owner)
        {
            return Err("Another user owns this migration.");
        }
        Ok(json!({
            "status": state.status,
            "output": state.output,
            "token": state.token,
            "cidr": state.cidr,
            "keepTailscale": state.keep_tailscale,
            "exitCode": state.exit_code,
        }))
    }

    fn start(
        self: &Arc<Self>,
        owner: &str,
        payload: &Value,
        workflow_gate: &Mutex<()>,
        actions: &ActionControl,
    ) -> Result<Value, (u16, String)> {
        let cidr = payload
            .get("cidr")
            .and_then(Value::as_str)
            .ok_or((400, "A valid IPv4 subnet is required.".to_string()))?;
        let cidr = normalize_ipv4_cidr(cidr)
            .ok_or((400, "A valid IPv4 subnet is required.".to_string()))?;
        let keep_tailscale = match payload.get("keepTailscale") {
            None => false,
            Some(Value::Bool(value)) => *value,
            Some(_) => {
                return Err((
                    400,
                    "The fallback choice must be true or false.".to_string(),
                ))
            }
        };
        let script = env::var("TAILMOX_MIGRATION_SCRIPT")
            .unwrap_or_else(|_| "tailmox-migrate.py".to_string());
        let _gate = workflow_gate
            .lock()
            .map_err(|_| (500, "Workflow state is unavailable.".to_string()))?;
        if actions.is_running() {
            return Err((
                409,
                "Another Tailmox workflow is already running.".to_string(),
            ));
        }
        let mut state = self
            .state
            .lock()
            .map_err(|_| (500, "Migration state is unavailable.".to_string()))?;
        if matches!(
            state.status.as_str(),
            "running" | "awaiting_confirmation" | "applying"
        ) || state.process.is_some()
        {
            return Err((409, "A migration is already running.".to_string()));
        }
        state.owner = Some(owner.to_string());
        state.status = "running".to_string();
        state.output.clear();
        state.token = None;
        state.cidr = Some(cidr.clone());
        state.keep_tailscale = Some(keep_tailscale);
        state.exit_code = None;
        let mut command = Command::new("python3");
        command.arg(&script).arg(&cidr);
        if keep_tailscale {
            command.arg("--keep-tailscale");
        }
        let mut child = match command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(_) => {
                state.status = "failed".to_string();
                state.output = "Unable to start migration.".to_string();
                return Err((409, "Unable to start migration.".to_string()));
            }
        };
        let stdout = child
            .stdout
            .take()
            .ok_or((500, "Unable to capture migration output.".to_string()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or((500, "Unable to capture migration output.".to_string()))?;
        state.process = Some(child);
        drop(state);
        let migration = Arc::clone(self);
        thread::spawn(move || migration.read_output(stdout));
        let migration = Arc::clone(self);
        thread::spawn(move || migration.read_output(stderr));
        self.snapshot(owner)
            .map_err(|error| (409, error.to_string()))
    }

    fn read_output<R: Read>(self: Arc<Self>, mut stdout: R) {
        let mut buffer = [0u8; 1024];
        loop {
            let count = match stdout.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(count) => count,
            };
            let text = String::from_utf8_lossy(&buffer[..count]);
            if let Ok(mut state) = self.state.lock() {
                state.output.push_str(&text);
                if state.output.len() > MAX_MIGRATION_OUTPUT_BYTES {
                    let mut remove = state.output.len() - MAX_MIGRATION_OUTPUT_BYTES;
                    while !state.output.is_char_boundary(remove) {
                        remove += 1;
                    }
                    state.output.drain(..remove);
                }
                if state.status == "running" && state.output.contains(MIGRATION_PROMPT) {
                    if let Some(token) = secure_random_token() {
                        state.token = Some(token.clone());
                        state.status = "awaiting_confirmation".to_string();
                        let migration = Arc::clone(&self);
                        thread::spawn(move || {
                            thread::sleep(Duration::from_secs(600));
                            if let Ok(mut state) = migration.state.lock() {
                                if state.status == "awaiting_confirmation"
                                    && state.token.as_deref() == Some(token.as_str())
                                {
                                    state.status = "expired".to_string();
                                    state.token = None;
                                    if let Some(process) = state.process.as_mut() {
                                        let _ = process.kill();
                                    }
                                }
                            }
                        });
                    } else {
                        state.status = "failed".to_string();
                        state
                            .output
                            .push_str("\nUnable to create a secure approval token.");
                        if let Some(process) = state.process.as_mut() {
                            let _ = process.kill();
                        }
                    }
                }
            }
        }
        let process = self
            .state
            .lock()
            .ok()
            .and_then(|mut state| state.process.take());
        if let Some(mut process) = process {
            let exit_code = process.wait().ok().and_then(|status| status.code());
            if let Ok(mut state) = self.state.lock() {
                if !matches!(state.status.as_str(), "expired" | "cancelled") {
                    state.status = if exit_code == Some(0) {
                        "succeeded".to_string()
                    } else {
                        "failed".to_string()
                    };
                }
                state.exit_code = exit_code;
                state.token = None;
            }
        }
    }

    fn decide(&self, owner: &str, payload: &Value) -> Result<Value, (u16, String)> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| (500, "Migration state is unavailable.".to_string()))?;
        if state.owner.as_deref() != Some(owner) || state.status != "awaiting_confirmation" {
            return Err((
                409,
                "No validated migration is waiting for your confirmation.".to_string(),
            ));
        }
        let token = payload.get("token").and_then(Value::as_str);
        if token.is_none() || token != state.token.as_deref() {
            return Err((400, "This dry-run plan is no longer valid.".to_string()));
        }
        let decision = payload.get("decision").and_then(Value::as_str);
        if !matches!(decision, Some("DISABLE" | "cancel")) {
            return Err((400, "Type DISABLE to confirm.".to_string()));
        }
        let Some(process) = state.process.as_mut() else {
            state.status = "failed".to_string();
            state.token = None;
            return Err((
                409,
                "Migration process exited; run the dry run again.".to_string(),
            ));
        };
        let Some(stdin) = process.stdin.as_mut() else {
            state.status = "failed".to_string();
            state.token = None;
            return Err((
                409,
                "Migration process exited; run the dry run again.".to_string(),
            ));
        };
        let response = if decision == Some("DISABLE") {
            "DISABLE\n"
        } else {
            "cancel\n"
        };
        if stdin.write_all(response.as_bytes()).is_err() || stdin.flush().is_err() {
            state.status = "failed".to_string();
            state.token = None;
            return Err((
                409,
                "Migration process exited; run the dry run again.".to_string(),
            ));
        }
        state.status = if decision == Some("DISABLE") {
            "applying".to_string()
        } else {
            "cancelled".to_string()
        };
        state.token = None;
        drop(state);
        self.snapshot(owner)
            .map_err(|error| (409, error.to_string()))
    }
}

fn normalize_ipv4_cidr(value: &str) -> Option<String> {
    let (address, prefix) = value.split_once('/')?;
    let address = address.parse::<std::net::Ipv4Addr>().ok()?;
    let prefix = prefix.parse::<u32>().ok()?;
    if prefix > 32 {
        return None;
    }
    let address_number = u32::from(address);
    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    };
    if address_number & !mask != 0 {
        return None;
    }
    Some(format!("{address}/{prefix}"))
}

struct CommandOutput {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    timed_out: bool,
}

fn read_bounded<R: Read>(mut stream: R) -> Vec<u8> {
    let mut output = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(length) => {
                let keep = MAX_COMMAND_OUTPUT_BYTES
                    .saturating_sub(output.len())
                    .min(length);
                output.extend_from_slice(&buffer[..keep]);
            }
        }
    }
    output
}

fn run_command(program: &str, args: &[&str], timeout_seconds: u64) -> CommandOutput {
    run_command_with_input(program, args, timeout_seconds, None)
}

fn run_command_with_input(
    program: &str,
    args: &[&str],
    timeout_seconds: u64,
    input: Option<&[u8]>,
) -> CommandOutput {
    let child = Command::new(program)
        .args(args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(error) => {
            return CommandOutput {
                code: Some(127),
                stdout: String::new(),
                stderr: format!("{program}: {error}"),
                timed_out: false,
            }
        }
    };
    let stdin = input.and_then(|_| child.stdin.take()).map(|mut stdin| {
        let input = input.unwrap_or_default().to_vec();
        thread::spawn(move || {
            let _ = stdin.write_all(&input);
        })
    });
    let stdout = child
        .stdout
        .take()
        .map(|stream| thread::spawn(|| read_bounded(stream)));
    let stderr = child
        .stderr
        .take()
        .map(|stream| thread::spawn(|| read_bounded(stream)));
    let deadline = Instant::now() + Duration::from_secs(timeout_seconds);
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Ok(None) => {
                timed_out = true;
                let _ = child.kill();
                break child.wait().ok();
            }
            Err(_) => {
                let _ = child.kill();
                break child.wait().ok();
            }
        }
    };
    if let Some(stdin) = stdin {
        let _ = stdin.join();
    }
    let stdout = stdout
        .and_then(|reader| reader.join().ok())
        .unwrap_or_default();
    let stderr = stderr
        .and_then(|reader| reader.join().ok())
        .unwrap_or_default();
    CommandOutput {
        code: status.and_then(|status| status.code()),
        stdout: String::from_utf8_lossy(&stdout).trim().to_string(),
        stderr: String::from_utf8_lossy(&stderr).trim().to_string(),
        timed_out,
    }
}

fn tail_text(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_string();
    }
    let mut start = value.len() - max_bytes;
    while !value.is_char_boundary(start) {
        start += 1;
    }
    value[start..].to_string()
}

fn run_action_command(command: &mut Command, timeout_seconds: u64) -> CommandOutput {
    let mut child = match command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            return CommandOutput {
                code: Some(127),
                stdout: String::new(),
                stderr: error.to_string(),
                timed_out: false,
            }
        }
    };
    let stdout = child
        .stdout
        .take()
        .map(|stream| thread::spawn(|| read_bounded(stream)));
    let stderr = child
        .stderr
        .take()
        .map(|stream| thread::spawn(|| read_bounded(stream)));
    let deadline = Instant::now() + Duration::from_secs(timeout_seconds);
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Ok(None) => {
                timed_out = true;
                let _ = child.kill();
                break child.wait().ok();
            }
            Err(_) => {
                let _ = child.kill();
                break child.wait().ok();
            }
        }
    };
    let stdout = stdout
        .and_then(|reader| reader.join().ok())
        .unwrap_or_default();
    let stderr = stderr
        .and_then(|reader| reader.join().ok())
        .unwrap_or_default();
    CommandOutput {
        code: status.and_then(|status| status.code()),
        stdout: String::from_utf8_lossy(&stdout).trim().to_string(),
        stderr: String::from_utf8_lossy(&stderr).trim().to_string(),
        timed_out,
    }
}

fn run_action(action: &str, auth_key: Option<&str>) -> (Option<i32>, String, bool) {
    if action == "redeploy" {
        let git = env::var("TAILMOX_GIT_COMMAND").unwrap_or_else(|_| "git".to_string());
        let systemctl =
            env::var("TAILMOX_SYSTEMCTL_COMMAND").unwrap_or_else(|_| "systemctl".to_string());
        let deploy_dir = env::var("TAILMOX_DEPLOY_DIR").unwrap_or_else(|_| "/opt/tailmox".into());
        let mut output = Vec::new();
        for (program, args, directory) in [
            (
                git.as_str(),
                &["pull", "--ff-only"][..],
                Some(deploy_dir.as_str()),
            ),
            (
                systemctl.as_str(),
                &["restart", "tailmox-monitor.service"][..],
                None,
            ),
        ] {
            let mut command = Command::new(program);
            command.args(args);
            if let Some(directory) = directory {
                command.current_dir(directory);
            }
            let result = run_action_command(&mut command, 120);
            output.push(format!(
                "$ {} {}\n{}",
                program,
                args.join(" "),
                [result.stdout, result.stderr]
                    .into_iter()
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n")
            ));
            if result.code != Some(0) || result.timed_out {
                let code = if result.timed_out {
                    Some(124)
                } else {
                    result.code
                };
                return (code, output.join("\n\n"), result.timed_out);
            }
        }
        return (Some(0), output.join("\n\n"), false);
    }

    let tailmox = env::var("TAILMOX_COMMAND").unwrap_or_else(|_| "tailmox".to_string());
    let args: &[&str] = match action {
        "test" => &["test"],
        "backup-create" => &["backups", "create"],
        "stage" => &["stage"],
        "analytics-install" => &["analytics", "install"],
        "analytics-restart" => &["analytics", "restart"],
        "analytics-uninstall" => &["analytics", "uninstall"],
        _ => return (Some(2), "Unknown Tailmox workflow.".to_string(), false),
    };
    let mut command = Command::new(tailmox);
    command.args(args);
    if action == "stage" {
        if let Some(auth_key) = auth_key {
            command.env("TAILMOX_AUTH_KEY", auth_key);
        }
    }
    let result = run_action_command(&mut command, 3600);
    let mut output = [result.stdout, result.stderr]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if let Some(auth_key) = auth_key.filter(|key| !key.is_empty()) {
        output = output.replace(auth_key, "[REDACTED]");
    }
    (
        if result.timed_out {
            Some(124)
        } else {
            result.code
        },
        output,
        result.timed_out,
    )
}

fn parse_fields(output: &str) -> HashMap<String, String> {
    output
        .lines()
        .filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            Some((
                key.trim().to_ascii_lowercase().replace(' ', "_"),
                value.trim().to_string(),
            ))
        })
        .collect()
}

fn cmap_ip_address(raw: &str) -> &str {
    let raw = raw.trim();
    raw.split_whitespace()
        .find_map(|part| {
            part.strip_prefix("ip(")
                .and_then(|value| value.split_once(')').map(|(address, _)| address))
        })
        .unwrap_or(raw)
}

fn cmap_nodes(output: &str, prefix: &str) -> Vec<Map<String, Value>> {
    let mut nodes: HashMap<String, Map<String, Value>> = HashMap::new();
    for line in output.lines() {
        let Some((key, raw)) = line.trim().split_once(" = ") else {
            continue;
        };
        let parts: Vec<_> = key.split('.').collect();
        if parts.len() != 4 || parts[0] != prefix || parts[1] != "node" {
            continue;
        }
        let node = nodes.entry(parts[2].to_string()).or_default();
        let field = parts[3].split_whitespace().next().unwrap_or(parts[3]);
        let value = if field == "ip" {
            cmap_ip_address(raw)
        } else {
            raw.trim()
        };
        node.insert(field.to_string(), Value::String(value.to_string()));
    }
    let mut nodes: Vec<_> = nodes.into_iter().collect();
    nodes.sort_by_key(|(index, _)| index.parse::<u32>().unwrap_or(u32::MAX));
    nodes
        .into_iter()
        .take(MAX_CONFIGURED_NODES)
        .map(|(_, node)| node)
        .collect()
}

fn cmap_members(output: &str) -> Vec<Map<String, Value>> {
    let mut members: HashMap<String, Map<String, Value>> = HashMap::new();
    for line in output.lines() {
        let Some((key, raw)) = line.trim().split_once(" = ") else {
            continue;
        };
        let parts: Vec<_> = key.split('.').collect();
        if parts.len() != 4 || parts[0] != "runtime" || parts[1] != "members" {
            continue;
        }
        let member = members.entry(parts[2].to_string()).or_default();
        let field = parts[3].split_whitespace().next().unwrap_or(parts[3]);
        let value = if field == "ip" {
            cmap_ip_address(raw)
        } else {
            raw.trim()
        };
        member.insert(field.to_string(), Value::String(value.to_string()));
    }
    let mut members: Vec<_> = members.into_iter().collect();
    members.sort_by_key(|(node_id, _)| node_id.parse::<u32>().unwrap_or(u32::MAX));
    members
        .into_iter()
        .take(MAX_CONFIGURED_NODES)
        .map(|(node_id, mut member)| {
            member.insert("nodeid".to_string(), Value::String(node_id));
            member
        })
        .collect()
}

fn parse_quorum(output: &str) -> Vec<Value> {
    let mut in_nodes = false;
    let mut nodes = Vec::new();
    for line in output.lines() {
        let line = line.trim();
        if line.starts_with("Nodeid") {
            in_nodes = true;
            continue;
        }
        if !in_nodes || line.is_empty() || line.starts_with('-') {
            continue;
        }
        let parts: Vec<_> = line.split_whitespace().collect();
        if parts.len() >= 3 && parts[0].parse::<u32>().is_ok() {
            nodes.push(json!({
                "nodeid": parts[0],
                "votes": parts[1],
                "name": parts.iter().rev().find(|part| **part != "(local)").unwrap_or(&parts[2]),
                "local": line.contains("(local)"),
            }));
        }
    }
    nodes
}

fn corosync_member_health(
    configured_nodes: &[Map<String, Value>],
    active_members: &[Map<String, Value>],
    quorum_nodes: &[Value],
) -> Vec<Value> {
    let active_by_id: HashMap<_, _> = active_members
        .iter()
        .filter_map(|member| member.get("nodeid")?.as_str().map(|id| (id, member)))
        .collect();
    let configured_by_id: HashMap<_, _> = configured_nodes
        .iter()
        .filter_map(|node| node.get("nodeid")?.as_str().map(|id| (id, node)))
        .collect();
    let quorum_by_id: HashMap<_, _> = quorum_nodes
        .iter()
        .filter_map(|node| node.get("nodeid")?.as_str().map(|id| (id, node)))
        .collect();
    let mut node_ids: Vec<_> = active_by_id
        .keys()
        .chain(configured_by_id.keys())
        .chain(quorum_by_id.keys())
        .copied()
        .collect();
    node_ids.sort_by_key(|id| id.parse::<u32>().unwrap_or(u32::MAX));
    node_ids.dedup();
    node_ids
        .into_iter()
        .map(|node_id| {
            let configured = configured_by_id.get(node_id).copied();
            let member = active_by_id.get(node_id).copied();
            let quorum_node = quorum_by_id.get(node_id).copied();
            let status = member
                .and_then(|member| member.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("offline");
            let name = configured
                .and_then(|node| node.get("name"))
                .or_else(|| quorum_node.and_then(|node| node.get("name")))
                .or_else(|| member.and_then(|node| node.get("name")))
                .and_then(Value::as_str)
                .unwrap_or("");
            let ip = member
                .and_then(|member| member.get("ip"))
                .or_else(|| configured.and_then(|node| node.get("ring0_addr")))
                .and_then(Value::as_str)
                .unwrap_or("");
            let votes = configured
                .and_then(|node| node.get("quorum_votes"))
                .and_then(Value::as_str)
                .and_then(|value| value.parse::<i64>().ok())
                .or_else(|| {
                    quorum_node
                        .and_then(|node| node.get("votes"))
                        .and_then(Value::as_str)
                        .and_then(|value| value.parse::<i64>().ok())
                });
            json!({
                "nodeid": node_id,
                "name": name,
                "ip": ip,
                "votes": votes,
                "local": quorum_node
                    .and_then(|node| node.get("local"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                "status": status,
                "active": status == "joined",
                "configured": configured.is_some(),
                "join_count": member.and_then(|member| member.get("join_count")),
                "config_version": member.and_then(|member| member.get("config_version")),
            })
        })
        .collect()
}

fn optional_number(value: Option<&String>) -> Value {
    value
        .and_then(|value| value.parse::<i64>().ok())
        .map(Value::from)
        .unwrap_or(Value::Null)
}

fn current_timestamp() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default()
}

fn tailmox_state(
    state_path: &str,
    hostname: &str,
    configured_nodes: &[Map<String, Value>],
) -> Value {
    let mut state = json!({
        "active": false,
        "status": "missing",
        "detail": "state file missing",
        "stateFile": state_path,
        "clusterName": Value::Null,
        "memberCount": 0,
        "activeMemberCount": 0,
        "configuredNodeCount": configured_nodes.len(),
        "updatedAt": Value::Null,
        "localStatus": Value::Null,
        "tailscaleConfiguredNodeCount": 0,
    });
    let document: Value = match fs::read(state_path) {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(document) => document,
            Err(error) => {
                state["status"] = json!("error");
                state["detail"] = json!(error.to_string());
                return state;
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return state,
        Err(error) => {
            state["status"] = json!("error");
            state["detail"] = json!(error.to_string());
            return state;
        }
    };
    let Some(members) = document.get("members").and_then(Value::as_array) else {
        state["status"] = json!("error");
        state["detail"] = json!("state file has no member list");
        return state;
    };
    let active_members: Vec<_> = members
        .iter()
        .filter(|member| member.get("status").and_then(Value::as_str) == Some("active"))
        .collect();
    let local_member = members
        .iter()
        .find(|member| member.get("name").and_then(Value::as_str) == Some(hostname));
    let mut tailscale_configured = 0usize;
    for node in configured_nodes {
        let Some(name) = node.get("name").and_then(Value::as_str) else {
            continue;
        };
        let ring0 = node.get("ring0_addr").and_then(Value::as_str);
        let tailscale = active_members
            .iter()
            .find(|member| member.get("name").and_then(Value::as_str) == Some(name))
            .and_then(|member| member.get("tailscaleIPv4"))
            .and_then(Value::as_str);
        if ring0.is_some() && ring0 == tailscale {
            tailscale_configured += 1;
        }
    }
    let local_active = local_member
        .and_then(|member| member.get("status"))
        .and_then(Value::as_str)
        == Some("active");
    let all_configured =
        !configured_nodes.is_empty() && tailscale_configured == configured_nodes.len();
    let extra_active = active_members.len().saturating_sub(configured_nodes.len());
    let missing_active = configured_nodes.len().saturating_sub(tailscale_configured);
    state["active"] = json!(local_active && all_configured);
    state["status"] = json!(if local_active && all_configured && extra_active == 0 {
        "active"
    } else {
        "attention"
    });
    state["clusterName"] = document
        .get("cluster")
        .and_then(|cluster| cluster.get("name"))
        .cloned()
        .unwrap_or(Value::Null);
    state["memberCount"] = json!(members.len());
    state["activeMemberCount"] = json!(active_members.len());
    state["updatedAt"] = document.get("updatedAt").cloned().unwrap_or(Value::Null);
    state["localStatus"] = local_member
        .and_then(|member| member.get("status"))
        .cloned()
        .unwrap_or_else(|| json!("missing"));
    state["tailscaleConfiguredNodeCount"] = json!(tailscale_configured);
    state["detail"] = json!(if !local_active {
        format!(
            "local host is {}",
            state["localStatus"].as_str().unwrap_or("missing")
        )
    } else if missing_active > 0 {
        format!("{missing_active} configured node(s) are not using Tailmox addresses")
    } else if extra_active > 0 {
        format!("{extra_active} active state member(s) are not in corosync config")
    } else {
        "all configured corosync nodes match Tailmox state".to_string()
    });
    state
}

fn tailmox_update_status(workflow_gate: &Mutex<()>) -> Value {
    let mut state = TAILMOX_UPDATE_STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = current_timestamp();
    if now - state.checked_at < 60 {
        return json!({
            "checkedAt": state.checked_at,
            "available": state.available,
            "error": state.error,
        });
    }
    let _gate = match workflow_gate.lock() {
        Ok(gate) => gate,
        Err(_) => {
            state.checked_at = now;
            state.available = false;
            state.error = Some("Workflow state is unavailable.".to_string());
            return json!({
                "checkedAt": state.checked_at,
                "available": state.available,
                "error": state.error,
            });
        }
    };
    let git = env::var("TAILMOX_GIT_COMMAND").unwrap_or_else(|_| "git".to_string());
    let deploy_dir = env::var("TAILMOX_DEPLOY_DIR").unwrap_or_else(|_| "/opt/tailmox".into());
    let mut fetch = Command::new(&git);
    fetch.args(["fetch", "--quiet"]).current_dir(&deploy_dir);
    let fetch_result = run_action_command(&mut fetch, 30);
    let mut local = Command::new(&git);
    local.args(["rev-parse", "HEAD"]).current_dir(&deploy_dir);
    let local_result = if fetch_result.code == Some(0) && !fetch_result.timed_out {
        Some(run_action_command(&mut local, 5))
    } else {
        None
    };
    let mut upstream = Command::new(&git);
    upstream
        .args(["rev-parse", "@{u}"])
        .current_dir(&deploy_dir);
    let upstream_result = if local_result
        .as_ref()
        .map_or(false, |result| result.code == Some(0) && !result.timed_out)
    {
        Some(run_action_command(&mut upstream, 5))
    } else {
        None
    };
    let valid = fetch_result.code == Some(0)
        && !fetch_result.timed_out
        && local_result
            .as_ref()
            .map_or(false, |result| result.code == Some(0) && !result.timed_out)
        && upstream_result
            .as_ref()
            .map_or(false, |result| result.code == Some(0) && !result.timed_out);
    state.checked_at = now;
    state.available = valid
        && local_result.as_ref().map(|result| result.stdout.trim())
            != upstream_result.as_ref().map(|result| result.stdout.trim());
    state.error = (!valid).then(|| "Unable to check for Tailmox updates.".to_string());
    json!({
        "checkedAt": state.checked_at,
        "available": state.available,
        "error": state.error,
    })
}

fn run_status(workflow_gate: &Mutex<()>) -> Value {
    let hostname_result = run_command("hostname", &[], 2);
    let hostname = if hostname_result.stdout.is_empty() {
        "unknown"
    } else {
        &hostname_result.stdout
    };
    let corosync_service = run_command("systemctl", &["is-active", "corosync"], 2);
    let corosync_enabled = run_command("systemctl", &["is-enabled", "corosync"], 2);
    let pve_cluster_service = run_command("systemctl", &["is-active", "pve-cluster"], 2);
    let pvecm = run_command("pvecm", &["status"], 3);
    let quorum = run_command("corosync-quorumtool", &["-s"], 3);
    let tailscale = run_command("tailscale", &["status", "--json"], 3);
    let configured_output = run_command("corosync-cmapctl", &["nodelist"], 3);
    let members_output = run_command("corosync-cmapctl", &["runtime.members"], 3);
    let journal = run_command(
        "journalctl",
        &["-u", "corosync", "-n", "25", "--no-pager"],
        5,
    );

    let pvecm_fields = parse_fields(&pvecm.stdout);
    let configured_nodes = cmap_nodes(&configured_output.stdout, "nodelist");
    let active_members = cmap_members(&members_output.stdout);
    let quorum_nodes = parse_quorum(&quorum.stdout);
    let member_health = corosync_member_health(&configured_nodes, &active_members, &quorum_nodes);
    let offline_members: Vec<_> = member_health
        .iter()
        .filter(|member| !member["active"].as_bool().unwrap_or(false))
        .cloned()
        .collect();
    let mut web_hosts = Vec::new();
    for node in &configured_nodes {
        let host = node.get("ring0_addr").and_then(Value::as_str).unwrap_or("");
        let port = env::var("TAILMOX_MONITOR_PORT")
            .ok()
            .and_then(|value| value.parse::<u16>().ok())
            .unwrap_or(8088);
        let (running, detail) = match host.parse::<std::net::IpAddr>() {
            Ok(address) => {
                let target = std::net::SocketAddr::new(address, port);
                match TcpStream::connect_timeout(&target, Duration::from_secs(1)) {
                    Ok(_) => (true, "accepting connections".to_string()),
                    Err(error) => (false, error.to_string()),
                }
            }
            Err(_) if !host.is_empty() => match (host, port).to_socket_addrs() {
                Ok(mut addresses) => match addresses.next() {
                    Some(address) => {
                        match TcpStream::connect_timeout(&address, Duration::from_secs(1)) {
                            Ok(_) => (true, "accepting connections".to_string()),
                            Err(error) => (false, error.to_string()),
                        }
                    }
                    None => (false, "no address resolved".to_string()),
                },
                Err(error) => (false, error.to_string()),
            },
            Err(_) => (false, "Tailmox address is missing".to_string()),
        };
        web_hosts.push(json!({
            "nodeid": node.get("nodeid").cloned().unwrap_or(Value::Null),
            "name": node.get("name").and_then(Value::as_str).filter(|name| !name.is_empty()).unwrap_or(host),
            "host": host,
            "port": port,
            "running": running,
            "detail": detail,
        }));
    }
    let web_offline: Vec<_> = web_hosts
        .iter()
        .filter(|host| !host["running"].as_bool().unwrap_or(false))
        .cloned()
        .collect();
    let tailscale_data: Value = serde_json::from_str(&tailscale.stdout).unwrap_or(Value::Null);
    let tailscale_self = tailscale_data
        .get("Self")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let backend_state = tailscale_data
        .get("BackendState")
        .cloned()
        .unwrap_or(Value::Null);
    let services_active = corosync_service.stdout == "active";
    let pve_active = pve_cluster_service.stdout == "active";
    let quorate = pvecm_fields.get("quorate").map(String::as_str);
    let now = current_timestamp();
    let mut influx = collect_influx_health();
    merge_influx_export_state(&mut influx);
    let update = tailmox_update_status(workflow_gate);
    let member_count = member_health
        .iter()
        .filter(|member| member["active"].as_bool().unwrap_or(false))
        .count();
    let member_count_sample = json!({
        "timestamp": now,
        "memberCount": member_count,
        "quorumNodeCount": quorum_nodes.len(),
        "configuredNodeCount": configured_nodes.len(),
        "offlineNodeCount": offline_members.len(),
        "quorate": quorate == Some("Yes"),
    });
    push_history_sample(&MEMBER_COUNT_HISTORY, member_count_sample.clone(), 120);
    let influx_healthy = match influx.get("enabled").and_then(Value::as_bool) {
        Some(false) => true,
        Some(true) => influx.get("online").and_then(Value::as_bool) == Some(true),
        None => false,
    };
    let active = services_active && pve_active && quorate == Some("Yes");
    let error_results = [&pvecm, &quorum, &journal];
    let errors: Vec<_> = error_results
        .iter()
        .filter(|result| result.code.unwrap_or(1) > 1 && !result.stderr.is_empty())
        .map(|result| Value::String(result.stderr.clone()))
        .collect();
    let mtu_status = collect_mtu_history()["current"].clone();
    let state_path = env::var("TAILMOX_CLUSTER_STATE_FILE")
        .unwrap_or_else(|_| "/etc/pve/tailmox/state.json".to_string());
    let tailmox_state = tailmox_state(&state_path, hostname, &configured_nodes);
    let status = json!({
        "generatedAt": now,
        "hostname": hostname,
        "overall": if active && offline_members.is_empty() && web_offline.is_empty() && influx_healthy { "healthy" } else { "attention" },
        "services": {
            "corosync": {
                "active": services_active,
                "enabled": corosync_enabled.stdout,
                "detail": if corosync_service.stderr.is_empty() { corosync_service.stdout } else { corosync_service.stderr },
            },
            "pveCluster": {
                "active": pve_active,
                "detail": if pve_cluster_service.stderr.is_empty() { pve_cluster_service.stdout } else { pve_cluster_service.stderr },
            },
        },
        "cluster": {
            "name": pvecm_fields.get("name"),
            "configVersion": pvecm_fields.get("config_version"),
            "transport": pvecm_fields.get("transport"),
            "secureAuth": pvecm_fields.get("secure_auth"),
            "quorate": quorate,
            "expectedVotes": optional_number(pvecm_fields.get("expected_votes")),
            "totalVotes": optional_number(pvecm_fields.get("total_votes")),
            "highestExpected": optional_number(pvecm_fields.get("highest_expected")),
        },
        "tailmox": {
            "active": tailmox_state["active"],
            "status": tailmox_state["status"],
            "detail": tailmox_state["detail"],
            "stateFile": tailmox_state["stateFile"],
            "clusterName": tailmox_state["clusterName"],
            "memberCount": tailmox_state["memberCount"],
            "activeMemberCount": tailmox_state["activeMemberCount"],
            "configuredNodeCount": tailmox_state["configuredNodeCount"],
            "updatedAt": tailmox_state["updatedAt"],
            "localStatus": tailmox_state["localStatus"],
            "tailscaleConfiguredNodeCount": tailmox_state["tailscaleConfiguredNodeCount"],
        },
        "webservers": {
            "port": env::var("TAILMOX_MONITOR_PORT").ok().and_then(|value| value.parse::<u16>().ok()).unwrap_or(8088),
            "hosts": web_hosts,
            "offlineHosts": web_offline,
        },
        "tailmoxUpdate": update,
        "corosync": {
            "members": member_health,
            "activeMembers": active_members,
            "configuredNodes": configured_nodes,
            "offlineMembers": offline_members,
            "quorumNodes": quorum_nodes,
            "mtu": mtu_status,
            "memberCount": member_count_sample,
            "rawStatus": pvecm.stdout,
            "rawQuorum": quorum.stdout,
            "recentLogs": journal.stdout.lines().map(str::to_string).collect::<Vec<_>>(),
            "errors": errors,
        },
        "tailscale": {
            "self": tailscale_self,
            "backendState": backend_state,
        },
        "influxdb": influx,
    });
    export_status(&status);
    status
}

fn ping_link(member: &Map<String, Value>, measured_at: i64) -> Value {
    let ip = member.get("ip").and_then(Value::as_str).unwrap_or("");
    let output = run_command("ping", &["-c", "8", "-i", "0.2", "-W", "1", ip], 5);
    let raw = [output.stdout.as_str(), output.stderr.as_str()]
        .into_iter()
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let loss = raw
        .lines()
        .find(|line| line.contains(" packet loss"))
        .and_then(|line| line.split(" packet loss").next())
        .and_then(|value| value.split_whitespace().last())
        .and_then(|value| value.trim_end_matches('%').parse::<f64>().ok())
        .filter(|value| value.is_finite());
    let rtt = raw
        .lines()
        .find(|line| line.starts_with("rtt ") || line.starts_with("round-trip "))
        .and_then(|line| line.split_once(" = ").map(|(_, values)| values))
        .and_then(|values| {
            let values: Vec<_> = values
                .split('/')
                .take(4)
                .filter_map(|value| value.trim().trim_end_matches(" ms").parse::<f64>().ok())
                .collect();
            (values.len() == 4 && values.iter().all(|value| value.is_finite())).then_some(values)
        });
    let quality = if loss.is_none() {
        "unknown"
    } else if loss.unwrap_or(0.0) > 0.0 {
        "loss"
    } else if rtt.as_ref().map_or(false, |values| values[3] > 20.0) {
        "jittery"
    } else if rtt.as_ref().map_or(false, |values| values[1] > 150.0) {
        "slow"
    } else {
        "good"
    };
    json!({
        "nodeid": member.get("nodeid"),
        "ip": ip,
        "status": member.get("status"),
        "quality": quality,
        "packetLossPercent": loss,
        "minMs": rtt.as_ref().map(|values| values[0]),
        "avgMs": rtt.as_ref().map(|values| values[1]),
        "maxMs": rtt.as_ref().map(|values| values[2]),
        "jitterMs": rtt.as_ref().map(|values| values[3]),
        "lastUpdatedAt": measured_at,
        "raw": tail_text(&raw, 4096),
    })
}

fn collect_link_quality() -> Value {
    let mut state = LINK_QUALITY_STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = current_timestamp();
    if now - state.generated_at < LINK_QUALITY_TTL_SECONDS {
        return json!({"generatedAt": state.generated_at, "links": state.links});
    }

    let active_output = run_command("corosync-cmapctl", &["runtime.members"], 3);
    let configured_output = run_command("corosync-cmapctl", &["nodelist"], 3);
    let active_members = cmap_members(&active_output.stdout);
    let configured_nodes = cmap_nodes(&configured_output.stdout, "nodelist");
    let member_health = corosync_member_health(&configured_nodes, &active_members, &[]);
    let local_ips: HashSet<_> = run_command("tailscale", &["ip", "-4"], 3)
        .stdout
        .lines()
        .map(str::to_string)
        .collect();
    let tailscale = run_command("tailscale", &["status", "--json"], 3);
    let mut peer_names = HashMap::new();
    if let Ok(data) = serde_json::from_str::<Value>(&tailscale.stdout) {
        if let Some(peers) = data.get("Peer").and_then(Value::as_object) {
            for peer in peers.values() {
                let name = peer
                    .get("HostName")
                    .or_else(|| peer.get("DNSName"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if let Some(addresses) = peer.get("TailscaleIPs").and_then(Value::as_array) {
                    for address in addresses.iter().filter_map(Value::as_str) {
                        peer_names.insert(address.to_string(), name.to_string());
                    }
                }
            }
        }
    }

    let targets: Vec<_> = active_members
        .iter()
        .filter(|member| {
            member
                .get("ip")
                .and_then(Value::as_str)
                .map_or(false, |ip| !ip.is_empty() && !local_ips.contains(ip))
        })
        .cloned()
        .collect();
    let mut links: Vec<_> = thread::scope(|scope| {
        let workers: Vec<_> = targets
            .chunks(16)
            .map(|chunk| {
                scope.spawn(move || {
                    chunk
                        .iter()
                        .map(|member| ping_link(member, now))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        workers
            .into_iter()
            .filter_map(|worker| worker.join().ok())
            .flatten()
            .collect()
    });
    let member_names: HashMap<_, _> = member_health
        .iter()
        .filter_map(|member| {
            Some((
                member.get("nodeid")?.as_str()?,
                member.get("name")?.as_str()?,
            ))
        })
        .collect();
    let measured_node_ids: HashSet<_> = links
        .iter()
        .filter_map(|link| {
            link.get("nodeid")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect();
    for link in &mut links {
        let ip = link
            .get("ip")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let node_id = link
            .get("nodeid")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let hostname = member_names
            .get(node_id.as_str())
            .copied()
            .filter(|name| !name.is_empty())
            .or_else(|| peer_names.get(&ip).map(String::as_str))
            .unwrap_or("");
        if let Some(object) = link.as_object_mut() {
            object.insert("hostname".to_string(), json!(hostname));
        }
        let key = if hostname.is_empty() {
            ip.clone()
        } else {
            hostname.to_string()
        };
        if !key.is_empty() {
            let samples = match state.history.iter_mut().find(|(name, _)| name == &key) {
                Some((_, samples)) => samples,
                None => {
                    state.history.push((key.to_string(), Vec::new()));
                    &mut state.history.last_mut().expect("new history entry").1
                }
            };
            samples.push(json!({
                "timestamp": now,
                "hostname": hostname,
                "ip": ip,
                "avgMs": link.get("avgMs"),
                "maxMs": link.get("maxMs"),
                "jitterMs": link.get("jitterMs"),
                "packetLossPercent": link.get("packetLossPercent"),
            }));
            if samples.len() > LINK_QUALITY_HISTORY_LIMIT {
                samples.drain(..samples.len() - LINK_QUALITY_HISTORY_LIMIT);
            }
        }
    }
    for member in &member_health {
        let node_id = member.get("nodeid").and_then(Value::as_str).unwrap_or("");
        let ip = member.get("ip").and_then(Value::as_str).unwrap_or("");
        if member.get("active").and_then(Value::as_bool) == Some(true)
            || measured_node_ids.contains(node_id)
            || local_ips.contains(ip)
        {
            continue;
        }
        let hostname = member.get("name").and_then(Value::as_str).unwrap_or("");
        links.push(json!({
            "nodeid": node_id,
            "hostname": if hostname.is_empty() { peer_names.get(ip).map(String::as_str).unwrap_or("") } else { hostname },
            "ip": ip,
            "status": "offline",
            "quality": "offline",
            "packetLossPercent": Value::Null,
            "minMs": Value::Null,
            "avgMs": Value::Null,
            "maxMs": Value::Null,
            "jitterMs": Value::Null,
            "lastUpdatedAt": now,
            "raw": "",
        }));
    }
    state.generated_at = now;
    state.links = links;
    let links = state.links.clone();
    drop(state);
    let hostname = run_command("hostname", &[], 2).stdout;
    if !hostname.is_empty() {
        export_link_quality(&links, &hostname, now);
    }
    json!({"generatedAt": now, "links": links})
}

fn link_quality_history() -> Value {
    let _ = collect_link_quality();
    let state = LINK_QUALITY_STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut history = state.history.iter().collect::<Vec<_>>();
    history.sort_by(|left, right| left.0.cmp(&right.0));
    let series: Vec<_> = history
        .into_iter()
        .map(|(name, samples)| json!({"name": name, "samples": samples}))
        .collect();
    json!({"generatedAt": current_timestamp(), "series": series})
}

fn push_history_sample(history: &Mutex<Vec<Value>>, sample: Value, limit: usize) {
    let timestamp = sample.get("timestamp").and_then(Value::as_i64);
    let mut samples = history
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if samples
        .last()
        .and_then(|last| last.get("timestamp"))
        .and_then(Value::as_i64)
        != timestamp
    {
        samples.push(sample);
        if samples.len() > limit {
            let excess = samples.len() - limit;
            samples.drain(..excess);
        }
    }
}

fn cmap_value(output: &str, key: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let (candidate, value) = line.trim().split_once(" = ")?;
        (candidate.split_whitespace().next() == Some(key)).then(|| value.trim().to_string())
    })
}

fn cmap_number(output: &str, key: &str) -> Value {
    cmap_value(output, key)
        .and_then(|value| value.parse::<i64>().ok())
        .map(Value::from)
        .unwrap_or(Value::Null)
}

fn parse_cmap_stat_line(line: &str) -> Option<(String, Value)> {
    let (path, rest) = line.trim().split_once(" (")?;
    let (value_type, value) = rest.split_once(") = ")?;
    if value_type == "str" {
        return None;
    }
    let value = value.trim();
    if value.contains('.') {
        let value = value
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite())?;
        Some((path.to_string(), influx_json_number(value)))
    } else {
        Some((path.to_string(), Value::from(value.parse::<i64>().ok()?)))
    }
}

fn cmap_stat_node_link(value: &str, prefix: &str) -> Option<String> {
    value
        .strip_prefix(prefix)
        .filter(|value| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
        .map(str::to_string)
}

fn collect_cmap_stats() -> Result<usize, String> {
    let output = run_command("corosync-cmapctl", &["-m", "stats"], 8);
    if output.code != Some(0) || output.timed_out {
        let error = if output.stderr.is_empty() {
            "Unable to collect Corosync Knet statistics.".to_string()
        } else {
            tail_text(&output.stderr, 512)
        };
        set_influx_export_state(None, Some(&error));
        return Err(error);
    }
    let hostname = run_command("hostname", &[], 2).stdout;
    if hostname.is_empty() {
        let error = "Unable to determine local hostname for Knet statistics.";
        set_influx_export_state(None, Some(error));
        return Err(error.to_string());
    }
    let timestamp = current_timestamp();
    let mut lines = Vec::new();
    for line in output.stdout.lines() {
        let Some((path, value)) = parse_cmap_stat_line(line) else {
            continue;
        };
        let parts: Vec<_> = path.split('.').collect();
        if parts.len() < 5 || parts[1] != "knet" {
            continue;
        }
        let (Some(nodeid), Some(link)) = (
            cmap_stat_node_link(parts[2], "node"),
            cmap_stat_node_link(parts[3], "link"),
        ) else {
            continue;
        };
        let metric = parts[4..].join(".");
        if metric.is_empty() {
            continue;
        }
        append_influx_line(
            &mut lines,
            "tailmox_corosync_cmap_stat",
            &[
                ("host", json!(hostname)),
                ("path", json!(path)),
                ("family", json!("knet")),
                ("scope", json!(parts[2])),
                ("nodeid", json!(nodeid)),
                ("link", json!(link)),
                ("metric", json!(metric)),
            ],
            &[("value", value)],
            timestamp,
        );
        if lines.len() == 2048 {
            break;
        }
    }
    let count = lines.len();
    write_influx_lines(&lines).map_err(|_| "Unable to write Corosync Knet statistics.")?;
    Ok(count)
}

fn start_cmap_stats_exporter() {
    let interval = env::var("TAILMOX_CMAP_STATS_INTERVAL_SECONDS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(|value| value.clamp(1, 300))
        .unwrap_or(5);
    thread::spawn(move || loop {
        if let Err(error) = collect_cmap_stats() {
            set_influx_export_state(None, Some(&error));
        }
        thread::sleep(Duration::from_secs(interval));
    });
}

fn collect_mtu_history() -> Value {
    const KEYS: &[&str] = &[
        "runtime.config.totem.knet_mtu",
        "runtime.config.totem.knet_pmtud_interval",
        "runtime.config.totem.interface.0.knet_ping_interval",
        "runtime.config.totem.interface.0.knet_ping_timeout",
        "runtime.config.totem.token",
        "runtime.config.totem.token_retransmit",
        "runtime.config.totem.token_retransmits_before_loss_const",
        "runtime.config.totem.consensus",
        "runtime.config.totem.max_network_delay",
        "runtime.config.totem.max_messages",
        "runtime.config.totem.window_size",
        "runtime.config.totem.knet_compression_threshold",
        "runtime.config.totem.knet_compression_level",
    ];
    let cmap = run_command("corosync-cmapctl", KEYS, 3);
    let journal = run_command(
        "journalctl",
        &["-u", "corosync", "-n", "250", "--no-pager"],
        8,
    );
    let configured_mtu = cmap_number(&cmap.stdout, KEYS[0]);
    let discovered_mtu = journal.stdout.lines().find_map(|line| {
        let value = line.split_once("Global data MTU changed to:")?.1;
        value
            .trim()
            .split_whitespace()
            .next()
            .and_then(|value| value.parse::<i64>().ok())
            .map(Value::from)
    });
    let now = current_timestamp();
    let sample = json!({
        "timestamp": now,
        "configuredMtu": configured_mtu,
        "discoveredGlobalMtu": discovered_mtu,
        "displayMtu": discovered_mtu.clone().unwrap_or_else(|| configured_mtu.clone()),
        "automatic": configured_mtu.as_i64() == Some(0),
        "pmtudIntervalSeconds": cmap_number(&cmap.stdout, KEYS[1]),
        "knetPingIntervalMs": cmap_number(&cmap.stdout, KEYS[2]),
        "knetPingTimeoutMs": cmap_number(&cmap.stdout, KEYS[3]),
        "tokenMs": cmap_number(&cmap.stdout, KEYS[4]),
        "tokenRetransmitMs": cmap_number(&cmap.stdout, KEYS[5]),
        "tokenRetransmitsBeforeLoss": cmap_number(&cmap.stdout, KEYS[6]),
        "consensusMs": cmap_number(&cmap.stdout, KEYS[7]),
        "maxNetworkDelayMs": cmap_number(&cmap.stdout, KEYS[8]),
        "maxMessages": cmap_number(&cmap.stdout, KEYS[9]),
        "windowSize": cmap_number(&cmap.stdout, KEYS[10]),
        "knetCompressionThreshold": cmap_number(&cmap.stdout, KEYS[11]),
        "knetCompressionLevel": cmap_number(&cmap.stdout, KEYS[12]),
    });
    push_history_sample(&MTU_HISTORY, sample.clone(), 120);
    let history = MTU_HISTORY
        .lock()
        .map(|samples| samples.clone())
        .unwrap_or_default();
    let hostname = run_command("hostname", &[], 2).stdout;
    if !hostname.is_empty() {
        export_mtu_status(&sample, &hostname);
    }
    json!({
        "generatedAt": now,
        "current": sample,
        "history": history,
        "series": [{"name": hostname, "host": hostname, "samples": history}],
    })
}

fn member_count_history(workflow_gate: &Mutex<()>) -> Value {
    let mut samples = MEMBER_COUNT_HISTORY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if samples.is_empty() {
        drop(samples);
        let _ = run_status(workflow_gate);
        samples = MEMBER_COUNT_HISTORY
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
    }
    let samples = samples.clone();
    let current = samples.last().cloned().unwrap_or(Value::Null);
    let hostname = run_command("hostname", &[], 2).stdout;
    json!({
        "generatedAt": current_timestamp(),
        "current": current,
        "history": samples,
        "series": [{"name": hostname, "host": hostname, "samples": samples}],
    })
}

// Kept as a small dependency-free JSON encoder so the service can ship with the
// Rust standard library only.
#[cfg(test)]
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

fn send_json(stream: &mut TcpStream, status: &str, value: &Value) {
    match serde_json::to_vec(value) {
        Ok(body) => send_response(stream, status, "application/json", &body, &[]),
        Err(_) => send_response(
            stream,
            "500 Internal Server Error",
            "application/json",
            br#"{"error":"Unable to encode response."}"#,
            &[],
        ),
    }
}

fn read_template(name: &str, csrf_token: &str) -> std::io::Result<Vec<u8>> {
    let path = format!("web/monitor/{name}");
    let mut html = fs::read_to_string(path)?;
    if html.contains("__MONITOR_FORM_STYLE__") {
        let style = fs::read_to_string("web/monitor/monitor-forms.css")?;
        html = html.replace("__MONITOR_FORM_STYLE__", &style);
    }
    html = html.replace("__CSRF_TOKEN__", csrf_token);
    Ok(html.into_bytes())
}

fn send_page(stream: &mut TcpStream, name: &str, csrf_token: &str) {
    match read_template(name, csrf_token) {
        Ok(body) => send_response(
            stream,
            "200 OK",
            "text/html; charset=utf-8",
            &body,
            &[(
                "Set-Cookie",
                "tailmox_csrf=1; Path=/; SameSite=Strict; Secure",
            )],
        ),
        Err(_) => send_response(
            stream,
            "500 Internal Server Error",
            "text/plain; charset=utf-8",
            b"monitor page unavailable",
            &[],
        ),
    }
}

fn request_identity(headers: &HashMap<String, String>) -> Option<String> {
    if ["CF-Ray", "CF-Connecting-IP", "CF-IPCountry", "CDN-Loop"]
        .iter()
        .any(|name| headers.contains_key(&name.to_ascii_lowercase()))
    {
        return None;
    }
    headers
        .get("tailscale-user-login")
        .filter(|value| !value.trim().is_empty())
        .map(|value| value.trim().to_string())
}

fn python_json(script: &str) -> Option<Value> {
    let output = run_command("python3", &["-c", script], 5);
    if output.code != Some(0) || output.timed_out {
        return None;
    }
    serde_json::from_str(&output.stdout).ok()
}

fn safe_config_value(value: Option<&Value>, max_len: usize) -> Option<String> {
    let value = value.and_then(Value::as_str).unwrap_or("");
    if value.len() > max_len || value.chars().any(char::is_control) {
        return None;
    }
    Some(value.to_string())
}

fn valid_http_url(url: &str) -> bool {
    if url.len() > 2048 || url.chars().any(char::is_whitespace) || url.contains('#') {
        return false;
    }
    let Some(authority) = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .and_then(|remaining| remaining.split('/').next())
    else {
        return false;
    };
    !authority.is_empty()
        && !authority.contains('@')
        && !authority.contains('?')
        && !authority.contains('#')
}

fn influx_config() -> Option<InfluxConfig> {
    let value = python_json(
        "import json, runpy\nm=runpy.run_path('tailmox-monitor.py')\nprint(json.dumps(m['influx_config']()))",
    )?;
    let url = safe_config_value(value.get("url"), 2048)?;
    let token = safe_config_value(value.get("token"), 4096)?;
    let org = safe_config_value(value.get("org"), 256)?;
    let bucket = safe_config_value(value.get("bucket"), 256)?;
    if !token.is_empty() && token.chars().any(char::is_whitespace) {
        return None;
    }
    let url = url.trim_end_matches('/').to_string();
    if !url.is_empty() && !valid_http_url(&url) {
        return None;
    }
    Some(InfluxConfig {
        url,
        token,
        org,
        bucket,
    })
}

fn curl_config_value(value: &str) -> Option<String> {
    if value.chars().any(char::is_control) {
        return None;
    }
    Some(value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn curl_config_entry(name: &str, value: &str) -> Option<String> {
    Some(format!("{name} = \"{}\"\n", curl_config_value(value)?))
}

fn create_influx_body_file(body: &[u8]) -> Result<PathBuf, ()> {
    let token = secure_random_token().ok_or(())?;
    let path = env::temp_dir().join(format!(
        "tailmox-influx-{}-{token}.body",
        std::process::id()
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .map_err(|_| ())?;
    if file.write_all(body).is_err() {
        drop(file);
        let _ = fs::remove_file(&path);
        return Err(());
    }
    Ok(path)
}

fn remove_influx_body_file(path: Option<&PathBuf>) -> Result<(), ()> {
    if let Some(path) = path {
        fs::remove_file(path).map_err(|_| ())?;
    }
    Ok(())
}

fn curl_config(
    config: &InfluxConfig,
    method: &str,
    url: &str,
    headers: &[&str],
    body_path: Option<&PathBuf>,
    include_auth: bool,
) -> Result<String, ()> {
    let mut result = String::new();
    result.push_str("silent\nshow-error\n");
    result.push_str(&curl_config_entry("request", method).ok_or(())?);
    result.push_str(&curl_config_entry("url", url).ok_or(())?);
    if include_auth {
        result.push_str(
            &curl_config_entry("header", &format!("Authorization: Token {}", config.token))
                .ok_or(())?,
        );
    }
    for header in headers {
        result.push_str(&curl_config_entry("header", header).ok_or(())?);
    }
    if let Some(path) = body_path {
        let path = path.to_str().ok_or(())?;
        result.push_str(&curl_config_entry("data-binary", &format!("@{path}")).ok_or(())?);
    }
    Ok(result)
}

fn curl_request(
    config: &InfluxConfig,
    method: &str,
    url: &str,
    headers: &[&str],
    body: Option<&[u8]>,
    timeout_seconds: u64,
    capture_body: bool,
    include_auth: bool,
) -> Result<(String, u16), String> {
    let body_path = match body {
        Some(body) => Some(
            create_influx_body_file(body)
                .map_err(|_| "Unable to prepare InfluxDB request.".to_string())?,
        ),
        None => None,
    };
    let request = curl_config(
        config,
        method,
        url,
        headers,
        body_path.as_ref(),
        include_auth,
    );
    let max_time = timeout_seconds.to_string();
    let connect_timeout = timeout_seconds.min(3).to_string();
    let mut args = vec![
        "-q",
        "--config",
        "-",
        "--max-time",
        &max_time,
        "--connect-timeout",
        &connect_timeout,
    ];
    if !capture_body {
        args.extend(["--output", "/dev/null"]);
    }
    args.extend(["--write-out", "\n%{http_code}"]);
    let output = match request {
        Ok(request) => run_command_with_input(
            "curl",
            &args,
            timeout_seconds.saturating_add(3),
            Some(request.as_bytes()),
        ),
        Err(()) => {
            remove_influx_body_file(body_path.as_ref())
                .map_err(|_| "Unable to remove temporary InfluxDB request body.".to_string())?;
            return Err("Invalid InfluxDB request configuration.".to_string());
        }
    };
    remove_influx_body_file(body_path.as_ref())
        .map_err(|_| "Unable to remove temporary InfluxDB request body.".to_string())?;
    if output.timed_out || output.code != Some(0) {
        return Err(if output.stderr.is_empty() {
            "InfluxDB request failed.".to_string()
        } else {
            tail_text(&output.stderr, 512)
        });
    }
    split_http_status(&output.stdout)
        .ok_or_else(|| "InfluxDB returned an invalid HTTP response.".to_string())
}

fn split_http_status(output: &str) -> Option<(String, u16)> {
    if output.len() == 3 && output.bytes().all(|byte| byte.is_ascii_digit()) {
        return Some((String::new(), output.parse().ok()?));
    }
    let (body, status) = output.rsplit_once('\n')?;
    Some((body.to_string(), status.trim().parse().ok()?))
}

fn parse_csv_records(input: &str) -> Option<Vec<Vec<String>>> {
    let chars: Vec<_> = input.chars().collect();
    let mut records = Vec::new();
    let mut record = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut index = 0;
    while index < chars.len() {
        let current = chars[index];
        if quoted {
            if current == '"' {
                if chars.get(index + 1) == Some(&'"') {
                    field.push('"');
                    index += 1;
                } else {
                    quoted = false;
                }
            } else {
                field.push(current);
            }
        } else {
            match current {
                '"' if field.is_empty() => quoted = true,
                '"' => return None,
                ',' => record.push(std::mem::take(&mut field)),
                '\n' | '\r' => {
                    if current == '\r' && chars.get(index + 1) == Some(&'\n') {
                        index += 1;
                    }
                    if record.is_empty() && field.is_empty() {
                        records.push(Vec::new());
                    } else {
                        record.push(std::mem::take(&mut field));
                        records.push(std::mem::take(&mut record));
                    }
                    if records.len() > 10_000 {
                        return None;
                    }
                }
                _ => field.push(current),
            }
        }
        index += 1;
    }
    if quoted {
        return None;
    }
    if !record.is_empty() || !field.is_empty() {
        record.push(field);
        records.push(record);
    }
    (records.len() <= 10_000).then_some(records)
}

fn influx_time(value: &str) -> Option<i64> {
    let (date, time) = value.split_once('T').or_else(|| value.split_once(' '))?;
    if date.len() != 10 {
        return None;
    }
    let mut date_parts = date.split('-');
    let year = date_parts.next()?.parse::<i64>().ok()?;
    let month = date_parts.next()?.parse::<i64>().ok()?;
    let day = date_parts.next()?.parse::<i64>().ok()?;
    if date_parts.next().is_some() || !(1..=9999).contains(&year) || !(1..=12).contains(&month) {
        return None;
    }
    let (local_time, offset) = if let Some(time) = time.strip_suffix('Z') {
        (time, 0)
    } else {
        let offset_index = time
            .as_bytes()
            .iter()
            .enumerate()
            .skip(1)
            .find_map(|(index, byte)| matches!(byte, b'+' | b'-').then_some(index))?;
        let sign = if time.as_bytes()[offset_index] == b'+' {
            1
        } else {
            -1
        };
        let offset = time.get(offset_index + 1..)?;
        let (hours, minutes) = offset.split_once(':')?;
        if hours.len() != 2 || minutes.len() != 2 {
            return None;
        }
        let hours = hours.parse::<i64>().ok()?;
        let minutes = minutes.parse::<i64>().ok()?;
        if hours > 23 || minutes > 59 {
            return None;
        }
        (
            time.get(..offset_index)?,
            sign * (hours * 3600 + minutes * 60),
        )
    };
    let (local_time, fraction) = local_time
        .split_once('.')
        .map_or((local_time, None), |(time, fraction)| {
            (time, Some(fraction))
        });
    if fraction.is_some_and(|fraction| {
        fraction.is_empty() || !fraction.bytes().all(|byte| byte.is_ascii_digit())
    }) {
        return None;
    }
    let mut time_parts = local_time.split(':');
    let hour = time_parts.next()?.parse::<i64>().ok()?;
    let minute = time_parts.next()?.parse::<i64>().ok()?;
    let second = time_parts.next()?.parse::<i64>().ok()?;
    if time_parts.next().is_some() || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let days_in_month = match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if day < 1 || day > days_in_month {
        return None;
    }
    let adjusted_year = year - i64::from(month <= 2);
    let era = adjusted_year.div_euclid(400);
    let year_of_era = adjusted_year - era * 400;
    let adjusted_month = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * adjusted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days_since_epoch = era * 146_097 + day_of_era - 719_468;
    Some(days_since_epoch * 86_400 + hour * 3600 + minute * 60 + second - offset)
}

fn parse_influx_csv_rows(input: &str) -> Option<Vec<Value>> {
    let records = parse_csv_records(input)?;
    let mut header: Option<Vec<String>> = None;
    let mut rows = Vec::new();
    for mut record in records {
        if record.is_empty() {
            header = None;
            continue;
        }
        if record.first().map_or(false, |field| field.starts_with('#')) {
            continue;
        }
        if record
            .iter()
            .any(|field| matches!(field.as_str(), "_time" | "_field" | "_measurement"))
        {
            header = Some(record);
            continue;
        }
        let Some(columns) = header.as_ref() else {
            continue;
        };
        if record.len() < columns.len() {
            record.resize(columns.len(), String::new());
        }
        let mut row = Map::new();
        for (key, value) in columns.iter().zip(record) {
            row.insert(key.clone(), Value::String(value));
        }
        let timestamp = row
            .get("_time")
            .and_then(Value::as_str)
            .and_then(influx_time)
            .map(Value::from)
            .unwrap_or(Value::Null);
        row.insert("_timestamp".to_string(), timestamp);
        rows.push(Value::Object(row));
        if rows.len() > 4096 {
            return None;
        }
    }
    Some(rows)
}

fn url_encode(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

fn influx_query_rows(
    config: &InfluxConfig,
    flux: &str,
    timeout_seconds: u64,
) -> Result<Vec<Value>, ()> {
    if !config.enabled() {
        return Ok(Vec::new());
    }
    let query_url = format!(
        "{}/api/v2/query?org={}",
        config.url,
        url_encode(&config.org)
    );
    let body = serde_json::to_vec(&json!({"query": flux})).map_err(|_| ())?;
    let response = curl_request(
        config,
        "POST",
        &query_url,
        &["Content-Type: application/json", "Accept: text/csv"],
        Some(&body),
        timeout_seconds,
        true,
        true,
    );
    let (body, status) = match response {
        Ok(response) => response,
        Err(error) => {
            set_influx_export_state(None, Some(&error));
            return Ok(Vec::new());
        }
    };
    if !(200..300).contains(&status) {
        set_influx_export_state(None, Some(&format!("HTTP {status}")));
        return Ok(Vec::new());
    }
    parse_influx_csv_rows(&body).ok_or(())
}

fn influx_flux_string(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

fn influx_row_string<'a>(row: &'a Value, key: &str) -> Option<&'a str> {
    row.get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

fn influx_row_number(row: &Value, key: &str) -> Option<f64> {
    let value = row.get(key)?;
    let number = value
        .as_str()
        .and_then(|value| value.parse::<f64>().ok())
        .or_else(|| {
            value
                .as_f64()
                .or_else(|| value.as_i64().map(|value| value as f64))
        })?;
    number.is_finite().then_some(number)
}

fn influx_json_number(value: f64) -> Value {
    serde_json::Number::from_f64(value)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

fn influx_int_value(row: &Value, key: &str) -> Value {
    influx_row_number(row, key)
        .map(|value| Value::from(value as i64))
        .unwrap_or(Value::Null)
}

fn escape_influx_key(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace(' ', "\\ ")
        .replace(',', "\\,")
        .replace('=', "\\=")
}

fn influx_field_value(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::Bool(value) => Some(value.to_string()),
        Value::Number(value) if value.is_i64() || value.is_u64() => Some(format!("{value}i")),
        Value::Number(value) => Some(value.to_string()),
        Value::String(value) => Some(format!(
            "\"{}\"",
            value.replace('\\', "\\\\").replace('"', "\\\"")
        )),
        _ => None,
    }
}

fn influx_line_protocol(
    measurement: &str,
    tags: &[(&str, Value)],
    fields: &[(&str, Value)],
    timestamp: i64,
) -> Option<String> {
    let mut line = escape_influx_key(measurement);
    for (key, value) in tags {
        let value = match value {
            Value::String(value) => value.clone(),
            Value::Number(value) => value.to_string(),
            Value::Bool(value) => value.to_string(),
            _ => continue,
        };
        if !value.is_empty() {
            line.push(',');
            line.push_str(&escape_influx_key(key));
            line.push('=');
            line.push_str(&escape_influx_key(&value));
        }
    }
    let fields = fields
        .iter()
        .filter_map(|(key, value)| {
            Some(format!(
                "{}={}",
                escape_influx_key(key),
                influx_field_value(value)?
            ))
        })
        .collect::<Vec<_>>();
    if fields.is_empty() {
        return None;
    }
    line.push(' ');
    line.push_str(&fields.join(","));
    line.push(' ');
    line.push_str(&timestamp.saturating_mul(1_000_000_000).to_string());
    Some(line)
}

fn set_influx_export_state(result: Option<&Value>, fallback_error: Option<&str>) {
    let mut state = INFLUX_EXPORT_STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(result) = result {
        let last_write_at = result.get("lastWriteAt").and_then(Value::as_i64);
        let last_error = result
            .get("lastError")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(|value| tail_text(value, 512));
        if let Some(last_write_at) = last_write_at {
            state.last_write_at = Some(last_write_at);
            state.last_error = last_error;
        } else if last_error.is_some() {
            state.last_error = last_error;
        }
    } else {
        state.last_error = fallback_error.map(|value| tail_text(value, 512));
    }
}

fn write_influx_lines(lines: &[String]) -> Result<(), ()> {
    if lines.is_empty() {
        return Ok(());
    }
    let Some(config) = influx_config() else {
        set_influx_export_state(None, Some("Unable to read InfluxDB configuration."));
        return Err(());
    };
    if !config.enabled() {
        return Ok(());
    }
    if lines.len() > 2048 {
        set_influx_export_state(None, Some("InfluxDB batch exceeded the line limit."));
        return Err(());
    }
    let mut body = lines.join("\n").into_bytes();
    body.push(b'\n');
    if body.len() > MAX_COMMAND_OUTPUT_BYTES {
        set_influx_export_state(None, Some("InfluxDB batch exceeded the size limit."));
        return Err(());
    }
    let write_url = format!(
        "{}/api/v2/write?org={}&bucket={}&precision=ns",
        config.url,
        url_encode(&config.org),
        url_encode(&config.bucket)
    );
    match curl_request(
        &config,
        "POST",
        &write_url,
        &["Content-Type: text/plain; charset=utf-8"],
        Some(&body),
        5,
        false,
        true,
    ) {
        Ok((_, status)) if (200..300).contains(&status) => {
            set_influx_export_state(
                Some(&json!({"lastWriteAt": current_timestamp(), "lastError": Value::Null})),
                None,
            );
            Ok(())
        }
        Ok((_, status)) => {
            set_influx_export_state(None, Some(&format!("HTTP {status}")));
            Err(())
        }
        Err(error) => {
            set_influx_export_state(None, Some(&error));
            Err(())
        }
    }
}

fn merge_influx_export_state(value: &mut Value) {
    let Ok(state) = INFLUX_EXPORT_STATE.lock() else {
        return;
    };
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "lastWriteAt".to_string(),
            state.last_write_at.map(Value::from).unwrap_or(Value::Null),
        );
        object.insert(
            "lastError".to_string(),
            state
                .last_error
                .as_ref()
                .map(|error| Value::String(error.clone()))
                .unwrap_or(Value::Null),
        );
    }
}

fn append_influx_line(
    lines: &mut Vec<String>,
    measurement: &str,
    tags: &[(&str, Value)],
    fields: &[(&str, Value)],
    timestamp: i64,
) {
    if let Some(line) = influx_line_protocol(measurement, tags, fields, timestamp) {
        lines.push(line);
    }
}

fn export_status(status: &Value) {
    let timestamp = status["generatedAt"].as_i64().unwrap_or_default();
    let cluster = &status["cluster"];
    let services = &status["services"];
    let members = status["corosync"]["members"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let active_count = members
        .iter()
        .filter(|member| member["active"].as_bool() == Some(true))
        .count();
    let offline_count = members.len().saturating_sub(active_count);
    let mut lines = Vec::new();
    append_influx_line(
        &mut lines,
        "tailmox_cluster_status",
        &[
            ("host", status["hostname"].clone()),
            ("cluster", cluster["name"].clone()),
        ],
        &[
            ("healthy", json!(status["overall"] == "healthy")),
            ("corosync_active", services["corosync"]["active"].clone()),
            (
                "corosync_enabled",
                json!(services["corosync"]["enabled"] == "enabled"),
            ),
            (
                "pve_cluster_active",
                services["pveCluster"]["active"].clone(),
            ),
            ("quorate", json!(cluster["quorate"] == "Yes")),
            (
                "config_version",
                optional_number_from_value(&cluster["configVersion"]),
            ),
            ("transport", cluster["transport"].clone()),
            ("secure_auth", json!(cluster["secureAuth"] == "on")),
            ("expected_votes", cluster["expectedVotes"].clone()),
            ("total_votes", cluster["totalVotes"].clone()),
            ("highest_expected", cluster["highestExpected"].clone()),
            ("member_count", json!(active_count)),
            (
                "quorum_node_count",
                json!(status["corosync"]["quorumNodes"]
                    .as_array()
                    .map_or(0, Vec::len)),
            ),
            (
                "configured_node_count",
                json!(status["corosync"]["configuredNodes"]
                    .as_array()
                    .map_or(0, Vec::len)),
            ),
            ("offline_node_count", json!(offline_count)),
        ],
        timestamp,
    );
    for member in members {
        append_influx_line(
            &mut lines,
            "tailmox_corosync_member",
            &[
                ("host", status["hostname"].clone()),
                ("nodeid", member["nodeid"].clone()),
                ("member_ip", member["ip"].clone()),
            ],
            &[
                ("joined", member["active"].clone()),
                ("configured", member["configured"].clone()),
                ("status", member["status"].clone()),
                (
                    "join_count",
                    optional_number_from_value(&member["join_count"]),
                ),
                (
                    "config_version",
                    optional_number_from_value(&member["config_version"]),
                ),
                ("votes", member["votes"].clone()),
                ("local", member["local"].clone()),
            ],
            timestamp,
        );
    }
    let _ = write_influx_lines(&lines);
}

fn optional_number_from_value(value: &Value) -> Value {
    if let Some(number) = value.as_i64() {
        return Value::from(number);
    }
    value
        .as_str()
        .and_then(|value| value.trim().parse::<i64>().ok())
        .map(Value::from)
        .unwrap_or(Value::Null)
}

fn export_link_quality(links: &[Value], hostname: &str, timestamp: i64) {
    let mut lines = Vec::new();
    for link in links {
        append_influx_line(
            &mut lines,
            "tailmox_corosync_link_quality",
            &[
                ("host", json!(hostname)),
                ("peer_host", link["hostname"].clone()),
                ("peer_ip", link["ip"].clone()),
                ("nodeid", link["nodeid"].clone()),
            ],
            &[
                ("packet_loss_percent", link["packetLossPercent"].clone()),
                ("min_ms", link["minMs"].clone()),
                ("avg_ms", link["avgMs"].clone()),
                ("max_ms", link["maxMs"].clone()),
                ("jitter_ms", link["jitterMs"].clone()),
                ("quality", link["quality"].clone()),
                ("status", link["status"].clone()),
                ("joined", json!(link["status"] == "joined")),
            ],
            timestamp,
        );
    }
    let _ = write_influx_lines(&lines);
}

fn export_mtu_status(sample: &Value, hostname: &str) {
    const FIELDS: &[(&str, &str)] = &[
        ("configured_mtu", "configuredMtu"),
        ("discovered_global_mtu", "discoveredGlobalMtu"),
        ("display_mtu", "displayMtu"),
        ("automatic", "automatic"),
        ("pmtud_interval_seconds", "pmtudIntervalSeconds"),
        ("knet_ping_interval_ms", "knetPingIntervalMs"),
        ("knet_ping_timeout_ms", "knetPingTimeoutMs"),
        ("token_ms", "tokenMs"),
        ("token_retransmit_ms", "tokenRetransmitMs"),
        (
            "token_retransmits_before_loss",
            "tokenRetransmitsBeforeLoss",
        ),
        ("consensus_ms", "consensusMs"),
        ("max_network_delay_ms", "maxNetworkDelayMs"),
        ("max_messages", "maxMessages"),
        ("window_size", "windowSize"),
        ("knet_compression_threshold", "knetCompressionThreshold"),
        ("knet_compression_level", "knetCompressionLevel"),
    ];
    let fields = FIELDS
        .iter()
        .map(|(destination, source)| (*destination, sample[*source].clone()))
        .collect::<Vec<_>>();
    let timestamp = sample["timestamp"].as_i64().unwrap_or_default();
    let lines = influx_line_protocol(
        "tailmox_corosync_config",
        &[("host", json!(hostname))],
        &fields,
        timestamp,
    )
    .into_iter()
    .collect::<Vec<_>>();
    let _ = write_influx_lines(&lines);
}

fn test_history_series(rows: &[Value]) -> Vec<Value> {
    let mut groups = InfluxHistoryGroups::new();
    for row in rows {
        let Some(timestamp) = row.get("_timestamp").and_then(Value::as_i64) else {
            continue;
        };
        let Some(host) = influx_row_string(row, "host") else {
            continue;
        };
        let measurement = influx_row_string(row, "_measurement").unwrap_or("");
        let target = influx_row_string(row, "node")
            .map(str::to_string)
            .unwrap_or_else(|| {
                format!(
                    "port {}",
                    influx_row_string(row, "port").unwrap_or("unknown")
                )
            });
        let group = groups
            .entry((host.to_string(), measurement.to_string(), target))
            .or_default();
        let sample = group.entry(timestamp).or_insert_with(|| {
            let mut sample = Map::new();
            sample.insert("timestamp".to_string(), Value::from(timestamp));
            sample
        });
        let value = influx_row_number(row, "_value");
        match influx_row_string(row, "_field") {
            Some("average_ms" | "latency_ms") => {
                if let Some(value) = value {
                    sample.insert("avgMs".to_string(), influx_json_number(value));
                }
            }
            Some("maximum_ms") => {
                if let Some(value) = value {
                    sample.insert("maxMs".to_string(), influx_json_number(value));
                }
            }
            Some("packets_received") => {
                sample.insert("received".to_string(), influx_int_value(row, "_value"));
            }
            Some("packets_sent") => {
                sample.insert("sent".to_string(), influx_int_value(row, "_value"));
            }
            _ => {}
        }
    }
    groups
        .into_iter()
        .map(|((host, kind, target), samples)| {
            let samples: Vec<_> = samples
                .into_values()
                .rev()
                .take(720)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .map(Value::Object)
                .collect();
            json!({
                "name": format!("{host} → {target}"),
                "host": host,
                "target": target,
                "kind": kind,
                "samples": samples,
            })
        })
        .collect()
}

fn cmap_history_series(
    rows: &[Value],
    active_nodeids: &HashSet<String>,
    node_names: &HashMap<String, String>,
) -> Vec<Value> {
    let mut groups = InfluxHistoryGroups::new();
    for row in rows {
        let Some(timestamp) = row.get("_timestamp").and_then(Value::as_i64) else {
            continue;
        };
        let (Some(host), Some(nodeid), Some(link), Some(metric)) = (
            influx_row_string(row, "host"),
            influx_row_string(row, "nodeid"),
            influx_row_string(row, "link"),
            influx_row_string(row, "metric"),
        ) else {
            continue;
        };
        if (!active_nodeids.is_empty() && !active_nodeids.contains(nodeid))
            || node_names.get(nodeid).map_or(false, |name| name == host)
        {
            continue;
        }
        let group = groups
            .entry((host.to_string(), nodeid.to_string(), link.to_string()))
            .or_default();
        let sample = group.entry(timestamp).or_insert_with(|| {
            let mut sample = Map::new();
            sample.insert("timestamp".to_string(), Value::from(timestamp));
            sample
        });
        let Some(value) = influx_row_number(row, "_value") else {
            continue;
        };
        match metric {
            "latency_ave" => {
                sample.insert("latencyAvg".to_string(), influx_json_number(value));
            }
            "latency_max" => {
                sample.insert("latencyMax".to_string(), influx_json_number(value));
            }
            "tx_data_packets" => {
                sample.insert("txPackets".to_string(), influx_json_number(value));
            }
            "rx_data_packets" => {
                sample.insert("rxPackets".to_string(), influx_json_number(value));
            }
            metric if metric.contains("error") => {
                let errors = sample
                    .get("errors")
                    .and_then(Value::as_f64)
                    .unwrap_or_default()
                    + value;
                sample.insert("errors".to_string(), influx_json_number(errors));
            }
            _ => {}
        }
    }

    let mut series = groups
        .into_iter()
        .map(|((host, nodeid, link), samples)| {
            let mut previous_latency: Option<f64> = None;
            let mut previous_tx: Option<f64> = None;
            let mut previous_rx: Option<f64> = None;
            let mut previous_errors: Option<f64> = None;
            let samples: Vec<_> = samples
                .into_values()
                .rev()
                .take(720)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .map(|mut sample| {
                    for (field, previous, delta_field, absolute) in [
                        ("latencyAvg", &mut previous_latency, "jitter", true),
                        ("txPackets", &mut previous_tx, "txPacketDelta", false),
                        ("rxPackets", &mut previous_rx, "rxPacketDelta", false),
                        ("errors", &mut previous_errors, "errorDelta", false),
                    ] {
                        if let Some(value) = sample.get(field).and_then(Value::as_f64) {
                            let derived = previous.as_ref().map(|previous| {
                                if absolute {
                                    (value - previous).abs()
                                } else {
                                    (value - previous).max(0.0)
                                }
                            });
                            if let Some(derived) = derived {
                                sample.insert(delta_field.to_string(), influx_json_number(derived));
                            } else if absolute {
                                sample.insert(delta_field.to_string(), Value::from(0));
                            }
                            *previous = Some(value);
                        }
                    }
                    Value::Object(sample)
                })
                .collect();
            let hostname = node_names.get(&nodeid);
            let peer_name = hostname
                .cloned()
                .unwrap_or_else(|| format!("node {nodeid}"));
            json!({
                "name": format!("{host} → {peer_name} link {link}"),
                "host": host,
                "hostname": hostname,
                "nodeid": nodeid,
                "link": link,
                "samples": samples,
            })
        })
        .collect::<Vec<_>>();
    series.sort_by(|left, right| {
        let left_nodeid = left["nodeid"]
            .as_str()
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or_default();
        let right_nodeid = right["nodeid"]
            .as_str()
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or_default();
        let left_link = left["link"]
            .as_str()
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or_default();
        let right_link = right["link"]
            .as_str()
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or_default();
        left["host"]
            .as_str()
            .cmp(&right["host"].as_str())
            .then_with(|| left_nodeid.cmp(&right_nodeid))
            .then_with(|| left_link.cmp(&right_link))
    });
    series
}

fn history_node_data() -> (HashSet<String>, HashMap<String, String>) {
    let active_output = run_command("corosync-cmapctl", &["runtime.members"], 3);
    let configured_output = run_command("corosync-cmapctl", &["nodelist"], 3);
    let active_nodeids = cmap_members(&active_output.stdout)
        .into_iter()
        .filter(|member| member.get("status").and_then(Value::as_str) == Some("joined"))
        .filter_map(|member| {
            member
                .get("nodeid")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect();
    let node_names = cmap_nodes(&configured_output.stdout, "nodelist")
        .into_iter()
        .filter_map(|node| {
            Some((
                node.get("nodeid")?.as_str()?.to_string(),
                node.get("name")?.as_str()?.to_string(),
            ))
        })
        .collect();
    (active_nodeids, node_names)
}

fn collect_test_history() -> Result<Value, ()> {
    let config = influx_config();
    let bucket = config
        .as_ref()
        .filter(|config| config.enabled())
        .map(|config| config.bucket.as_str())
        .unwrap_or("");
    let series = if bucket.is_empty() {
        Vec::new()
    } else {
        let flux = format!(
            r#"from(bucket: "{}")
  |> range(start: -1h)
  |> filter(fn: (r) => r._measurement == "tailmox_icmp" or r._measurement == "tailmox_tcp")
  |> filter(fn: (r) => r._field == "average_ms" or r._field == "maximum_ms" or r._field == "latency_ms" or r._field == "packets_received" or r._field == "packets_sent")
  |> aggregateWindow(every: 1m, fn: last, createEmpty: false)
  |> sort(columns: ["_time"])
  |> limit(n: 120)"#,
            influx_flux_string(&bucket)
        );
        test_history_series(&influx_query_rows(config.as_ref().ok_or(())?, &flux, 8)?)
    };
    Ok(json!({"generatedAt": current_timestamp(), "series": series}))
}

fn collect_cmap_knet_history() -> Result<Value, ()> {
    let config = influx_config();
    let bucket = config
        .as_ref()
        .filter(|config| config.enabled())
        .map(|config| config.bucket.as_str())
        .unwrap_or("");
    let series = if bucket.is_empty() {
        Vec::new()
    } else {
        let flux = format!(
            r#"from(bucket: "{}")
  |> range(start: -1h)
  |> filter(fn: (r) => r._measurement == "tailmox_corosync_cmap_stat")
  |> filter(fn: (r) => r.family == "knet")
  |> filter(fn: (r) => exists r.nodeid and exists r.link and exists r.metric)
  |> filter(fn: (r) => r._field == "value")
  |> filter(fn: (r) => r.metric == "latency_ave" or r.metric == "latency_max" or r.metric == "tx_data_packets" or r.metric == "rx_data_packets" or r.metric =~ /.*error.*/)
  |> aggregateWindow(every: 1m, fn: last, createEmpty: false)
  |> sort(columns: ["_time"])
  |> limit(n: 120)"#,
            influx_flux_string(&bucket)
        );
        let rows = influx_query_rows(config.as_ref().ok_or(())?, &flux, 12)?;
        let (active_nodeids, node_names) = history_node_data();
        cmap_history_series(&rows, &active_nodeids, &node_names)
    };
    Ok(json!({"generatedAt": current_timestamp(), "series": series}))
}

fn public_hostname(value: Option<&Value>) -> Option<String> {
    let value = value?.as_str()?.trim();
    let label = value.trim_end_matches('.');
    if label.is_empty()
        || label.len() > 160
        || !label.as_bytes()[0].is_ascii_alphanumeric()
        || !label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
        || !label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        || label.parse::<std::net::IpAddr>().is_ok()
    {
        return None;
    }
    Some(label.to_string())
}

fn public_number(value: &Value) -> bool {
    value
        .as_f64()
        .map(|number| number.is_finite() && number.abs() <= PUBLIC_MAX_NUMBER)
        .unwrap_or(false)
}

fn public_graph_series(
    source: &Value,
    prefix: &str,
    sample_fields: &[&str],
    label_fields: &[&str],
    hostname_fields: &[&str],
    allow_test_kind: bool,
) -> Vec<Value> {
    let mut sanitized = Vec::new();
    for item in source
        .get("series")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .take(64)
    {
        let Some(source_samples) = item.get("samples").and_then(Value::as_array) else {
            continue;
        };
        let first_sample = source_samples.len().saturating_sub(120);
        let mut samples = Vec::new();
        for source_sample in &source_samples[first_sample..] {
            let Some(timestamp) = source_sample
                .get("timestamp")
                .filter(|value| public_number(value))
            else {
                continue;
            };
            let mut sample = Map::new();
            sample.insert("timestamp".to_string(), timestamp.clone());
            for field in sample_fields {
                let Some(value) = source_sample.get(*field) else {
                    continue;
                };
                if matches!(*field, "automatic" | "quorate") {
                    if value.is_boolean() {
                        sample.insert((*field).to_string(), value.clone());
                    }
                } else if public_number(value) {
                    sample.insert((*field).to_string(), value.clone());
                }
            }
            if sample.len() > 1 {
                samples.push(Value::Object(sample));
            }
        }
        if samples.is_empty() {
            continue;
        }

        let labels: Vec<_> = label_fields
            .iter()
            .map(|field| public_hostname(item.get(*field)))
            .collect();
        let name = if !labels.is_empty() && labels.iter().all(Option::is_some) {
            labels.into_iter().flatten().collect::<Vec<_>>().join(" → ")
        } else {
            format!("{prefix} {}", sanitized.len() + 1)
        };
        let mut public_item = json!({"name": name, "samples": samples});
        if allow_test_kind {
            if let Some(kind @ ("tailmox_icmp" | "tailmox_tcp")) =
                item.get("kind").and_then(Value::as_str)
            {
                public_item["kind"] = json!(kind);
            }
        }
        for field in hostname_fields {
            if let Some(value) = public_hostname(item.get(*field)) {
                public_item[*field] = json!(value);
            }
        }
        sanitized.push(public_item);
    }
    sanitized
}

fn public_graphs(sources: &Value) -> Value {
    json!({
        "mtu": {"series": public_graph_series(
            &sources["mtu"], "Node",
            &["displayMtu", "configuredMtu", "discoveredGlobalMtu", "automatic", "pmtudIntervalSeconds"],
            &["host"], &[], false,
        )},
        "members": {"series": public_graph_series(
            &sources["members"], "Node",
            &["memberCount", "quorumNodeCount", "configuredNodeCount", "offlineNodeCount", "quorate"],
            &["host"], &[], false,
        )},
        "linkQuality": {"series": public_graph_series(
            &sources["linkQuality"], "Link",
            &["avgMs", "maxMs", "jitterMs", "packetLossPercent"],
            &["name"], &[], false,
        )},
        "cmapKnet": {"series": public_graph_series(
            &sources["cmapKnet"], "Link",
            &["latencyAvg", "latencyMax", "jitter", "txPacketDelta", "rxPacketDelta", "errorDelta"],
            &["host", "hostname"], &[], false,
        )},
        "tests": {"series": public_graph_series(
            &sources["tests"], "Test",
            &["avgMs", "maxMs", "received", "sent"],
            &["host", "target"], &[], true,
        )},
    })
}

fn public_link_quality_details(link_quality: &Value) -> Vec<Value> {
    link_quality
        .get("links")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .take(64)
        .map(|link| {
            let mut item = json!({
                "hostname": public_hostname(link.get("hostname"))
                    .unwrap_or_else(|| "unknown peer".to_string()),
            });
            for field in ["status", "quality"] {
                if let Some(value) = link.get(field).and_then(Value::as_str) {
                    item[field] = json!(value.chars().take(32).collect::<String>());
                }
            }
            for field in [
                "packetLossPercent",
                "avgMs",
                "maxMs",
                "jitterMs",
                "lastUpdatedAt",
            ] {
                if let Some(value) = link.get(field).filter(|value| public_number(value)) {
                    item[field] = value.clone();
                }
            }
            item
        })
        .collect()
}

fn public_snapshot(status: &Value, link_quality: &Value, graph_sources: &Value) -> Value {
    let members = status["corosync"]["members"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let link_counts = link_quality["links"].as_array().into_iter().flatten().fold(
        json!({"healthy": 0, "degraded": 0, "offline": 0, "unknown": 0}),
        |mut counts, link| {
            let quality = link["quality"].as_str().unwrap_or("");
            let status = link["status"].as_str().unwrap_or("");
            let key = if status == "offline" || quality == "offline" {
                "offline"
            } else if matches!(quality, "loss" | "jittery" | "slow") {
                "degraded"
            } else if matches!(quality, "good" | "healthy") {
                "healthy"
            } else {
                "unknown"
            };
            counts[key] = json!(counts[key].as_u64().unwrap_or(0) + 1);
            counts
        },
    );
    let active_members = members
        .iter()
        .filter(|member| member["active"].as_bool() == Some(true))
        .count();
    let web_hosts = status["webservers"]["hosts"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let web_online = web_hosts
        .iter()
        .filter(|host| host["running"].as_bool() == Some(true))
        .count();
    let configured_members = members.len();
    let generated_at = status["generatedAt"].clone();
    let history_sample = json!({
        "timestamp": generated_at,
        "activeMembers": active_members,
        "configuredMembers": configured_members,
        "healthyLinks": link_counts["healthy"],
        "degradedLinks": link_counts["degraded"],
        "offlineLinks": link_counts["offline"],
        "webOnline": web_online,
        "webTotal": web_hosts.len(),
    });
    let mut history = PUBLIC_SNAPSHOT_HISTORY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if history.last().and_then(|sample| sample.get("timestamp")) != Some(&generated_at) {
        history.push(history_sample);
        if history.len() > PUBLIC_SNAPSHOT_HISTORY_LIMIT {
            let excess = history.len() - PUBLIC_SNAPSHOT_HISTORY_LIMIT;
            history.drain(..excess);
        }
    }

    let influx = &status["influxdb"];
    let metrics_configured = influx["enabled"].as_bool().unwrap_or(false);
    json!({
        "schemaVersion": 5,
        "generatedAt": generated_at,
        "monitorHostname": public_hostname(status.get("hostname"))
            .map_or(Value::Null, |value| json!(value)),
        "overall": match status["overall"].as_str() {
            Some("healthy" | "attention") => status["overall"].clone(),
            _ => json!("unknown"),
        },
        "services": {
            "corosync": status["services"]["corosync"]["active"].as_bool().unwrap_or(false),
            "proxmoxCluster": status["services"]["pveCluster"]["active"].as_bool().unwrap_or(false),
            "tailscale": status["tailscale"]["backendState"] == "Running",
        },
        "cluster": {
            "quorate": status["cluster"]["quorate"] == "Yes",
            "activeMembers": active_members,
            "configuredMembers": configured_members,
            "offlineMembers": configured_members.saturating_sub(active_members),
        },
        "links": link_counts,
        "linkQualityDetails": public_link_quality_details(link_quality),
        "web": {"online": web_online, "total": web_hosts.len()},
        "metrics": {
            "configured": metrics_configured,
            "online": if metrics_configured { influx["online"].clone() } else { Value::Null },
        },
        "history": history.clone(),
        "graphs": public_graphs(graph_sources),
    })
}

fn write_public_snapshot(path: &str, workflow_gate: &Mutex<()>) -> Result<(), String> {
    let status = run_status(workflow_gate);
    let link_quality = collect_link_quality();
    let graph_sources = json!({
        "mtu": collect_mtu_history(),
        "members": member_count_history(workflow_gate),
        "linkQuality": link_quality_history(),
        "cmapKnet": collect_cmap_knet_history().map_err(|_| "unable to collect Corosync history")?,
        "tests": collect_test_history().map_err(|_| "unable to collect test history")?,
    });
    let snapshot = public_snapshot(&status, &link_quality, &graph_sources);
    let contents = serde_json::to_vec(&snapshot).map_err(|_| "unable to encode public snapshot")?;
    if contents.len() > 2 * 1024 * 1024 {
        return Err("public snapshot exceeds the size limit".to_string());
    }

    let destination = PathBuf::from(path);
    let parent = destination
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    fs::create_dir_all(parent).map_err(|_| "unable to create public snapshot directory")?;
    let token = secure_random_token().ok_or("unable to create public snapshot")?;
    let temporary = parent.join(format!(
        ".tailmox-public-snapshot-{}-{token}.tmp",
        std::process::id()
    ));
    let result: Result<(), String> = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&temporary)
            .map_err(|_| "unable to create temporary public snapshot".to_string())?;
        file.set_permissions(fs::Permissions::from_mode(0o644))
            .map_err(|_| "unable to set public snapshot permissions".to_string())?;
        file.write_all(&contents)
            .and_then(|_| file.write_all(b"\n"))
            .map_err(|_| "unable to write public snapshot".to_string())?;
        file.sync_all()
            .map_err(|_| "unable to sync public snapshot".to_string())?;
        fs::rename(&temporary, &destination)
            .map_err(|_| "unable to replace public snapshot".to_string())?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn start_public_snapshot_exporter(workflow_gate: Arc<Mutex<()>>) {
    let Ok(path) = env::var("TAILMOX_PUBLIC_SNAPSHOT_FILE") else {
        return;
    };
    if path.is_empty() {
        return;
    }
    let interval = env::var("TAILMOX_PUBLIC_SNAPSHOT_INTERVAL_SECONDS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(|value| value.clamp(10, 300))
        .unwrap_or(30);
    thread::spawn(move || loop {
        if let Err(error) = write_public_snapshot(&path, &workflow_gate) {
            eprintln!("Unable to refresh public monitor snapshot: {error}");
        }
        thread::sleep(Duration::from_secs(interval));
    });
}

fn python_operation(payload: &Value) -> Result<(u16, Value), ()> {
    let script = r#"
import json, runpy, sys, tailmox_config
payload = json.load(sys.stdin)
try:
    monitor = runpy.run_path("tailmox-monitor.py")
    operation = payload.get("_operation")
    if operation == "influxdb":
        result = monitor["save_influx_config"](payload)
    elif operation == "security":
        identity_operation = payload.get("operation")
        if identity_operation == "create":
            result = tailmox_config.create_identity()
        elif identity_operation == "import":
            result = tailmox_config.install_identity(str(payload.get("identity", "")))
        else:
            raise ValueError("Unknown identity operation.")
        result = monitor["initialize_encrypted_configuration"](result)
    elif operation == "proposal":
        proposal_id = str(payload.get("_proposal_id", ""))
        result = tailmox_config.decide_proposal(proposal_id, str(payload.get("decision", "")))
        if result.get("activated"):
            monitor["remove_legacy_config"]()
    else:
        raise ValueError("Unknown configuration operation.")
    print(json.dumps(result))
except (ValueError, TypeError, json.JSONDecodeError) as error:
    print(json.dumps({"_httpStatus": 400, "error": str(error)}))
except RuntimeError as error:
    print(json.dumps({"_httpStatus": 409, "error": str(error)}))
except OSError as error:
    print(json.dumps({"_httpStatus": 500, "error": str(error)}))
"#;
    let mut request = payload.clone();
    let output = run_command_with_input(
        "python3",
        &["-c", script],
        25,
        Some({
            if let Some(object) = request.as_object_mut() {
                object.remove("_httpStatus");
            }
            serde_json::to_string(&request).map_err(|_| ())?.as_bytes()
        }),
    );
    if output.timed_out || output.code != Some(0) {
        return Err(());
    }
    let mut response: Value = serde_json::from_str(&output.stdout).map_err(|_| ())?;
    let status = response
        .get("_httpStatus")
        .and_then(Value::as_u64)
        .unwrap_or(200) as u16;
    if let Some(object) = response.as_object_mut() {
        object.remove("_httpStatus");
    }
    Ok((status, response))
}

fn valid_proposal_id(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn identity_status() -> Value {
    python_json("import json, tailmox_config; print(json.dumps(tailmox_config.identity_status()))")
        .unwrap_or_else(|| json!({"configured": false, "error": "Identity status is unavailable."}))
}

fn config_proposals() -> Value {
    python_json("import json, tailmox_config; print(json.dumps(tailmox_config.list_proposals()))")
        .unwrap_or_else(|| json!([]))
}

fn config_readable() -> bool {
    python_json(
        "import json, tailmox_config\ntry:\n tailmox_config.current_config()\n print('true')\nexcept Exception:\n print('false')",
    )
    .map(|value| value.as_bool().unwrap_or(false))
    .unwrap_or(false)
}

fn influx_settings() -> Value {
    let Some(config) = influx_config() else {
        return json!({
            "url": "",
            "org": "",
            "bucket": "",
            "tokenConfigured": false,
            "enabled": false,
            "lastWriteAt": Value::Null,
            "lastError": "Unable to read encrypted InfluxDB configuration.",
        });
    };
    let enabled = config.enabled();
    let token_configured = !config.token.is_empty();
    let mut settings = json!({
        "url": config.url,
        "org": config.org,
        "bucket": config.bucket,
        "tokenConfigured": token_configured,
        "enabled": enabled,
        "lastWriteAt": Value::Null,
        "lastError": Value::Null,
    });
    merge_influx_export_state(&mut settings);
    settings
}

fn collect_influx_health() -> Value {
    let Some(config) = influx_config() else {
        return json!({
            "enabled": false,
            "online": Value::Null,
            "detail": "Invalid InfluxDB configuration.",
            "lastWriteAt": Value::Null,
            "lastError": "Unable to read InfluxDB configuration.",
        });
    };
    let mut health = json!({
        "enabled": config.enabled(),
        "online": Value::Null,
        "detail": "not configured",
        "lastWriteAt": Value::Null,
        "lastError": Value::Null,
    });
    if config.enabled() {
        let url = format!("{}/health", config.url);
        match curl_request(
            &config,
            "GET",
            &url,
            &["Accept: application/json"],
            None,
            3,
            false,
            false,
        ) {
            Ok((_, status)) => {
                health["online"] = Value::Bool(status < 300);
                health["detail"] = Value::String(format!("HTTP {status}"));
            }
            Err(error) => {
                health["online"] = Value::Bool(false);
                health["detail"] = Value::String(error);
            }
        }
    }
    merge_influx_export_state(&mut health);
    health
}

fn parse_migration_subnets(output: &str) -> Result<Value, ()> {
    let interfaces: Value = serde_json::from_str(output).map_err(|_| ())?;
    let interfaces = interfaces.as_array().ok_or(())?;
    let mut networks: BTreeMap<(u32, u8), Vec<Value>> = BTreeMap::new();
    for interface in interfaces {
        let name = interface.get("ifname").and_then(Value::as_str).ok_or(())?;
        if name == "lo" || name.starts_with("tailscale") {
            continue;
        }
        let addresses = match interface.get("addr_info") {
            None => continue,
            Some(addresses) => addresses.as_array().ok_or(())?,
        };
        for address in addresses {
            let address = address.as_object().ok_or(())?;
            if address.get("family").and_then(Value::as_str) != Some("inet") {
                continue;
            }
            let ip = address
                .get("local")
                .and_then(Value::as_str)
                .and_then(|value| value.parse::<Ipv4Addr>().ok())
                .ok_or(())?;
            let prefix = address
                .get("prefixlen")
                .and_then(Value::as_u64)
                .and_then(|prefix| u8::try_from(prefix).ok())
                .filter(|prefix| *prefix <= 32)
                .ok_or(())?;
            if ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() {
                continue;
            }
            let mask = if prefix == 0 {
                0
            } else {
                u32::MAX << (32 - prefix)
            };
            let network = u32::from(ip) & mask;
            let attachment = json!({"name": name, "address": ip.to_string()});
            let attachments = networks.entry((network, prefix)).or_default();
            if !attachments.contains(&attachment) {
                attachments.push(attachment);
            }
        }
    }
    let subnets: Vec<_> = networks
        .into_iter()
        .map(|((network, prefix), interfaces)| {
            let network = Ipv4Addr::from(network);
            json!({
                "cidr": format!("{network}/{prefix}"),
                "interfaces": interfaces,
            })
        })
        .collect();
    Ok(json!({"subnets": subnets}))
}

fn migration_subnets() -> Value {
    let output = run_command("ip", &["-j", "-4", "addr", "show", "scope", "global"], 10);
    if output.timed_out || output.code != Some(0) {
        return json!({"error":"Unable to read host IPv4 subnets. You can enter a subnet manually."});
    }
    parse_migration_subnets(&output.stdout).unwrap_or_else(
        |_| json!({"error":"Unable to read host IPv4 subnets. You can enter a subnet manually."}),
    )
}

fn legacy_config_exists() -> bool {
    let legacy = env::var("TAILMOX_LEGACY_CONFIG_FILE")
        .or_else(|_| env::var("TAILMOX_CONF_FILE"))
        .unwrap_or_else(|_| "/etc/pve/tailmox/tailmox.conf".to_string());
    let influx = env::var("TAILMOX_INFLUXDB_ENV_FILE")
        .unwrap_or_else(|_| "/etc/tailmox-monitor.env".to_string());
    fs::metadata(legacy).is_ok() || fs::metadata(influx).is_ok()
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
    let header_end = bytes.windows(4).position(|window| window == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&bytes[..header_end]);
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
    let content_length = match headers.get("content-length") {
        Some(value) => match value.parse::<usize>() {
            Ok(length) => length,
            Err(_) => {
                send_response(
                    stream,
                    "400 Bad Request",
                    "application/json",
                    br#"{"error":"Invalid Content-Length."}"#,
                    &[],
                );
                return None;
            }
        },
        None => 0,
    };
    if content_length > MAX_REQUEST_BYTES {
        send_response(
            stream,
            "413 Content Too Large",
            "application/json",
            br#"{"error":"The request is too large."}"#,
            &[],
        );
        return None;
    }
    let mut body = bytes[header_end + 4..].to_vec();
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
    let (method, raw_path, headers, body) = request;
    let original_path = raw_path.split('?').next().unwrap_or(&raw_path);
    let redirect_prefix = if original_path == "/monitor" || original_path.starts_with("/monitor/") {
        "/monitor"
    } else if original_path == "/control" || original_path.starts_with("/control/") {
        "/control"
    } else {
        ""
    };
    let mut path = original_path.to_string();
    if path == "/monitor" || path == "/control" {
        path = "/".to_string();
    } else if let Some(rest) = path
        .strip_prefix("/monitor/")
        .or_else(|| path.strip_prefix("/control/"))
    {
        path = format!("/{}", rest);
    }

    if method == "GET" && path == "/health" {
        send_page(stream, "health.html", "");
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
            if identity_status()["configured"].as_bool() != Some(true) {
                send_page(stream, "id.html", &config.csrf_token);
            } else {
                send_page(stream, "index.html", &config.csrf_token);
            }
        }
        ("GET", "/id") | ("GET", "/editInfluxDB") => {
            send_page(stream, "id.html", &config.csrf_token);
        }
        ("GET", "/settings") => {
            if identity_status()["configured"].as_bool() != Some(true) {
                let location = format!("{redirect_prefix}/id");
                send_response(
                    stream,
                    "302 Found",
                    "text/plain; charset=utf-8",
                    b"",
                    &[("Location", &location)],
                );
            } else {
                send_page(stream, "settings.html", &config.csrf_token);
            }
        }
        ("GET", "/disable") => {
            send_page(stream, "../disable.html", &config.csrf_token);
        }
        ("GET", "/api/status") => {
            let status = run_status(&config.workflow_gate);
            send_json(stream, "200 OK", &status);
        }
        ("GET", "/api/link-quality") => send_json(stream, "200 OK", &collect_link_quality()),
        ("GET", "/api/link-quality-history") => {
            send_json(stream, "200 OK", &link_quality_history())
        }
        ("GET", "/api/mtu-history") => send_json(stream, "200 OK", &collect_mtu_history()),
        ("GET", "/api/member-count-history") => send_json(
            stream,
            "200 OK",
            &member_count_history(&config.workflow_gate),
        ),
        ("GET", "/api/cmap-knet-history") => match collect_cmap_knet_history() {
            Ok(value) => send_json(stream, "200 OK", &value),
            Err(()) => send_response(
                stream,
                "503 Service Unavailable",
                "application/json",
                br#"{"error":"Unable to read Corosync Knet history."}"#,
                &[],
            ),
        },
        ("GET", "/api/test-history") => match collect_test_history() {
            Ok(value) => send_json(stream, "200 OK", &value),
            Err(()) => send_response(
                stream,
                "503 Service Unavailable",
                "application/json",
                br#"{"error":"Unable to read test history."}"#,
                &[],
            ),
        },
        ("GET", "/api/security") => {
            send_json(
                stream,
                "200 OK",
                &json!({
                    "identity": identity_status(),
                    "proposals": config_proposals(),
                    "legacyConfiguration": legacy_config_exists(),
                    "configReadable": config_readable(),
                    "csrfToken": config.csrf_token.as_str(),
                }),
            );
        }
        ("GET", "/api/actions") => send_json(stream, "200 OK", &config.actions.snapshot()),
        ("GET", "/api/migration/subnets") => {
            let result = migration_subnets();
            if result.get("error").is_some() {
                send_json(stream, "503 Service Unavailable", &result);
            } else {
                send_json(stream, "200 OK", &result);
            }
        }
        ("GET", "/api/migration") => match request_identity(&headers) {
            Some(owner) => match config.migration.snapshot(&owner) {
                Ok(snapshot) => send_json(stream, "200 OK", &snapshot),
                Err(error) => send_json(stream, "409 Conflict", &json!({"error": error})),
            },
            None => send_response(
                stream,
                "403 Forbidden",
                "application/json",
                br#"{"error":"Tailmox settings require Tailscale Serve user identity."}"#,
                &[],
            ),
        },
        ("GET", "/api/influxdb") => send_json(stream, "200 OK", &influx_settings()),
        ("POST", "/api/migration/start") => {
            handle_migration_post(stream, &headers, &body, config, true)
        }
        ("POST", "/api/migration/decide") => {
            handle_migration_post(stream, &headers, &body, config, false)
        }
        ("POST", action_path) if action_path.starts_with("/api/actions/") => handle_action_post(
            stream,
            &headers,
            &body,
            config,
            &action_path["/api/actions/".len()..],
        ),
        ("POST", "/api/security") => {
            handle_config_post(stream, &headers, &body, config, "security")
        }
        ("POST", "/api/influxdb") => {
            handle_config_post(stream, &headers, &body, config, "influxdb")
        }
        ("POST", proposal_path) if proposal_path.starts_with("/api/proposals/") => {
            let proposal_id = &proposal_path["/api/proposals/".len()..];
            if !valid_proposal_id(proposal_id) {
                send_response(
                    stream,
                    "404 Not Found",
                    "text/plain; charset=utf-8",
                    b"not found",
                    &[],
                );
            } else {
                let mut payload = parse_json_body(&body);
                if let Some(object) = payload.as_object_mut() {
                    object.insert("_operation".to_string(), Value::String("proposal".into()));
                    object.insert(
                        "_proposal_id".to_string(),
                        Value::String(proposal_id.to_string()),
                    );
                }
                handle_config_operation(stream, &headers, payload, config);
            }
        }
        _ => send_response(
            stream,
            "404 Not Found",
            "text/plain; charset=utf-8",
            b"not found",
            &[],
        ),
    }
}

fn parse_json_body(body: &[u8]) -> Value {
    if body.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(body).unwrap_or(Value::Null)
    }
}

fn handle_config_post(
    stream: &mut TcpStream,
    headers: &HashMap<String, String>,
    body: &[u8],
    config: &Config,
    operation: &str,
) {
    let mut payload = parse_json_body(body);
    if let Some(object) = payload.as_object_mut() {
        object.insert("_operation".to_string(), Value::String(operation.into()));
    }
    handle_config_operation(stream, headers, payload, config);
}

fn handle_migration_post(
    stream: &mut TcpStream,
    headers: &HashMap<String, String>,
    body: &[u8],
    config: &Config,
    start: bool,
) {
    let Some(owner) = request_identity(headers) else {
        send_response(
            stream,
            "403 Forbidden",
            "application/json",
            br#"{"error":"Tailmox settings require Tailscale Serve user identity."}"#,
            &[],
        );
        return;
    };
    if headers.get("x-csrf-token").map(String::as_str) != Some(config.csrf_token.as_str()) {
        send_response(
            stream,
            "403 Forbidden",
            "application/json",
            br#"{"error":"Invalid CSRF token."}"#,
            &[],
        );
        return;
    }
    let payload = parse_json_body(body);
    if !payload.is_object() {
        send_response(
            stream,
            "400 Bad Request",
            "application/json",
            br#"{"error":"Expected a JSON object."}"#,
            &[],
        );
        return;
    }
    let result = if start {
        config
            .migration
            .start(&owner, &payload, &config.workflow_gate, &config.actions)
    } else {
        config.migration.decide(&owner, &payload)
    };

    match result {
        Ok(snapshot) => send_json(stream, "202 Accepted", &snapshot),
        Err((status, error)) => {
            let status = match status {
                400 => "400 Bad Request",
                409 => "409 Conflict",
                _ => "500 Internal Server Error",
            };
            send_json(stream, status, &json!({"error": error}));
        }
    }
}

fn handle_action_post(
    stream: &mut TcpStream,
    headers: &HashMap<String, String>,
    body: &[u8],
    config: &Config,
    action: &str,
) {
    if request_identity(headers).is_none() {
        send_response(
            stream,
            "403 Forbidden",
            "application/json",
            br#"{"error":"Tailmox settings require Tailscale Serve user identity."}"#,
            &[],
        );
        return;
    }
    if headers.get("x-csrf-token").map(String::as_str) != Some(config.csrf_token.as_str()) {
        send_response(
            stream,
            "403 Forbidden",
            "application/json",
            br#"{"error":"Invalid CSRF token."}"#,
            &[],
        );
        return;
    }
    let payload = parse_json_body(body);
    if !payload.is_object() {
        send_response(
            stream,
            "400 Bad Request",
            "application/json",
            br#"{"error":"Expected a JSON object."}"#,
            &[],
        );
        return;
    }
    match config
        .actions
        .start(action, &payload, &config.workflow_gate, &config.migration)
    {
        Ok(snapshot) => send_json(stream, "202 Accepted", &snapshot),
        Err((status, error)) => {
            let status = match status {
                400 => "400 Bad Request",
                409 => "409 Conflict",
                _ => "500 Internal Server Error",
            };
            send_json(stream, status, &json!({"error": error}));
        }
    }
}

fn handle_config_operation(
    stream: &mut TcpStream,
    headers: &HashMap<String, String>,
    payload: Value,
    config: &Config,
) {
    if request_identity(headers).is_none() {
        send_response(
            stream,
            "403 Forbidden",
            "application/json",
            br#"{"error":"Tailmox settings require Tailscale Serve user identity."}"#,
            &[],
        );
        return;
    }
    if headers.get("x-csrf-token").map(String::as_str) != Some(config.csrf_token.as_str()) {
        send_response(
            stream,
            "403 Forbidden",
            "application/json",
            br#"{"error":"Invalid CSRF token."}"#,
            &[],
        );
        return;
    }
    if payload.is_null() || !payload.is_object() {
        send_response(
            stream,
            "400 Bad Request",
            "application/json",
            br#"{"error":"Expected a JSON object."}"#,
            &[],
        );
        return;
    }
    let _config_gate = match config.config_gate.lock() {
        Ok(gate) => gate,
        Err(_) => {
            send_response(
                stream,
                "500 Internal Server Error",
                "application/json",
                br#"{"error":"Configuration state is unavailable."}"#,
                &[],
            );
            return;
        }
    };
    match python_operation(&payload) {
        Ok((status, value)) => {
            let status = match status {
                200 => "200 OK",
                400 => "400 Bad Request",
                409 => "409 Conflict",
                _ => "500 Internal Server Error",
            };
            send_json(stream, status, &value);
        }
        Err(()) => send_response(
            stream,
            "500 Internal Server Error",
            "application/json",
            br#"{"error":"Configuration operation failed."}"#,
            &[],
        ),
    }
}

fn handle_connection(mut stream: TcpStream, config: Config) {
    if let Some(request) = read_request(&mut stream) {
        route(&mut stream, request, &config);
    }
}

fn secure_random_token() -> Option<String> {
    if let Ok(mut file) = fs::File::open("/dev/urandom") {
        let mut bytes = [0u8; 32];
        if file.read_exact(&mut bytes).is_ok() {
            return Some(bytes.iter().map(|byte| format!("{byte:02x}")).collect());
        }
    }
    None
}

fn secure_csrf_token() -> String {
    secure_random_token().expect("operating system randomness is unavailable")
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
        migration: Arc::new(MigrationControl::new()),
        actions: Arc::new(ActionControl::new()),
        workflow_gate: Arc::new(Mutex::new(())),
        config_gate: Arc::new(Mutex::new(())),
    };
    let listener = TcpListener::bind((config.host.as_str(), config.port)).unwrap_or_else(|error| {
        panic!(
            "cannot listen on {}:{}: {}",
            config.host, config.port, error
        )
    });
    listener.set_nonblocking(false).ok();
    start_cmap_stats_exporter();
    start_public_snapshot_exporter(Arc::clone(&config.workflow_gate));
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

    #[test]
    fn identity_headers_not_supplied_by_tailscale_serve_are_rejected() {
        let mut headers = HashMap::new();
        headers.insert(
            "x-tailscale-user-login".to_string(),
            "user@example.com".to_string(),
        );
        headers.insert("tailscale-user".to_string(), "user@example.com".to_string());
        assert_eq!(request_identity(&headers), None);
    }

    #[test]
    fn cmap_output_preserves_node_ids_and_typed_values() {
        let configured = cmap_nodes(
            "nodelist.node.0.nodeid (u32) = 3\nnodelist.node.0.name (str) = node-c\nnodelist.node.0.ring0_addr (str) = 100.64.0.3\n",
            "nodelist",
        );
        assert_eq!(configured[0]["nodeid"], "3");
        assert_eq!(configured[0]["name"], "node-c");

        let members = cmap_members(
            "runtime.members.3.status (str) = joined\nruntime.members.3.ip (str) = ip(100.64.0.3)\n",
        );
        assert_eq!(members[0]["nodeid"], "3");
        assert_eq!(members[0]["ip"], "100.64.0.3");
    }

    #[test]
    fn cmap_stats_accept_numeric_values_and_reject_strings() {
        assert_eq!(
            parse_cmap_stat_line("stats.knet.node2.link1.latency_ave (u64) = 2.5"),
            Some(("stats.knet.node2.link1.latency_ave".to_string(), json!(2.5)))
        );
        assert_eq!(
            parse_cmap_stat_line("stats.knet.node2.link1.tx_data_packets (u64) = 10"),
            Some((
                "stats.knet.node2.link1.tx_data_packets".to_string(),
                json!(10)
            ))
        );
        assert_eq!(
            parse_cmap_stat_line("stats.knet.node2.link1.status (str) = ready"),
            None
        );
    }

    #[test]
    fn influx_line_protocol_escapes_tags_and_typed_fields() {
        let line = influx_line_protocol(
            "metric name",
            &[("host", json!("node,a=b"))],
            &[("count", json!(3)), ("note", json!("say \"hi\""))],
            10,
        );
        assert_eq!(
            line.as_deref(),
            Some("metric\\ name,host=node\\,a\\=b count=3i,note=\"say \\\"hi\\\"\" 10000000000")
        );
    }

    #[test]
    fn influx_csv_parser_handles_annotations_quotes_and_multiple_tables() {
        let input = concat!(
            "#datatype,string,long,dateTime:RFC3339,double,string,string\n",
            ",result,table,_time,_value,_field,_measurement\n",
            ",,0,2026-12-08T20:00:00Z,2.5,average_ms,tailmox_icmp\n",
            "\n",
            "#datatype,string,long,dateTime:RFC3339,string,string,string\n",
            ",result,table,_time,_value,_field,_measurement\n",
            ",,1,2026-12-08T20:01:00Z,\"node, b\",host,tailmox_icmp\n",
        );
        let rows = parse_influx_csv_rows(input).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0]["_timestamp"],
            influx_time("2026-12-08T20:00:00Z").unwrap()
        );
        assert_eq!(rows[1]["_value"], "node, b");
        assert_eq!(
            rows[1]["_timestamp"],
            influx_time("2026-12-08T20:01:00Z").unwrap()
        );
    }

    #[test]
    fn influx_rfc3339_time_normalizes_offsets_and_rejects_malformed_values() {
        assert_eq!(
            influx_time("2026-12-08T22:00:00+02:00"),
            influx_time("2026-12-08T20:00:00Z")
        );
        assert_eq!(influx_time("T"), None);
        assert_eq!(influx_time("2026-02-30T20:00:00Z"), None);
        assert_eq!(influx_time("2026-12-08T20:00:00+02"), None);
    }

    #[test]
    fn migration_subnet_parser_groups_lan_interfaces_and_filters_special_addresses() {
        let output = json!([
            {"ifname":"eth0","addr_info":[
                {"family":"inet","local":"192.168.10.4","prefixlen":24},
                {"family":"inet6","local":"fe80::1","prefixlen":64}
            ]},
            {"ifname":"eth1","addr_info":[
                {"family":"inet","local":"192.168.10.5","prefixlen":24}
            ]},
            {"ifname":"tailscale0","addr_info":[
                {"family":"inet","local":"100.64.0.1","prefixlen":10}
            ]},
            {"ifname":"lo","addr_info":[
                {"family":"inet","local":"127.0.0.1","prefixlen":8}
            ]},
            {"ifname":"eth2","addr_info":[
                {"family":"inet","local":"169.254.1.1","prefixlen":16},
                {"family":"inet","local":"0.0.0.0","prefixlen":0}
            ]}
        ])
        .to_string();
        let subnets = parse_migration_subnets(&output).unwrap();
        assert_eq!(
            subnets,
            json!({"subnets":[{
                "cidr":"192.168.10.0/24",
                "interfaces":[
                    {"name":"eth0","address":"192.168.10.4"},
                    {"name":"eth1","address":"192.168.10.5"}
                ]
            }]})
        );
    }

    #[test]
    fn migration_subnet_parser_rejects_malformed_ip_output() {
        assert!(parse_migration_subnets("{}").is_err());
        assert!(parse_migration_subnets(
            r#"[{"ifname":"eth0","addr_info":[{"family":"inet","local":"192.168.1.1","prefixlen":33}]}]"#
        )
        .is_err());
    }

    #[test]
    fn test_history_groups_rows_and_preserves_sample_fields() {
        let rows = vec![
            json!({"_timestamp":10,"_measurement":"tailmox_icmp","host":"node-a","node":"node-b","_field":"average_ms","_value":"2.5"}),
            json!({"_timestamp":10,"_measurement":"tailmox_icmp","host":"node-a","node":"node-b","_field":"packets_received","_value":"7"}),
            json!({"_timestamp":11,"_measurement":"tailmox_tcp","host":"node-a","port":"443","_field":"latency_ms","_value":"4"}),
            json!({"_timestamp":null,"_measurement":"tailmox_tcp","host":"node-a","port":"443","_field":"latency_ms","_value":"4"}),
        ];
        let series = test_history_series(&rows);
        assert_eq!(series.len(), 2);
        assert_eq!(series[0]["name"], "node-a → node-b");
        assert_eq!(series[0]["samples"][0]["avgMs"], 2.5);
        assert_eq!(series[0]["samples"][0]["received"], 7);
        assert_eq!(series[1]["target"], "port 443");
        assert_eq!(series[1]["samples"][0]["avgMs"], 4.0);
    }

    #[test]
    fn cmap_history_filters_inactive_and_self_rows_and_calculates_deltas() {
        let rows = vec![
            json!({"_timestamp":10,"host":"node-a","nodeid":"2","link":"1","metric":"latency_ave","_value":"5"}),
            json!({"_timestamp":10,"host":"node-a","nodeid":"2","link":"1","metric":"tx_data_packets","_value":"100"}),
            json!({"_timestamp":10,"host":"node-a","nodeid":"2","link":"1","metric":"link_errors","_value":"2"}),
            json!({"_timestamp":11,"host":"node-a","nodeid":"2","link":"1","metric":"latency_ave","_value":"7"}),
            json!({"_timestamp":11,"host":"node-a","nodeid":"2","link":"1","metric":"tx_data_packets","_value":"110"}),
            json!({"_timestamp":11,"host":"node-a","nodeid":"2","link":"1","metric":"link_errors","_value":"5"}),
            json!({"_timestamp":10,"host":"node-a","nodeid":"3","link":"1","metric":"latency_ave","_value":"1"}),
            json!({"_timestamp":10,"host":"node-b","nodeid":"1","link":"1","metric":"latency_ave","_value":"1"}),
        ];
        let active = HashSet::from(["2".to_string()]);
        let names = HashMap::from([
            ("1".to_string(), "node-b".to_string()),
            ("2".to_string(), "node-b".to_string()),
        ]);
        let series = cmap_history_series(&rows, &active, &names);
        assert_eq!(series.len(), 1);
        assert_eq!(series[0]["name"], "node-a → node-b link 1");
        assert_eq!(series[0]["samples"][0]["jitter"], 0);
        assert_eq!(series[0]["samples"][1]["jitter"], 2.0);
        assert_eq!(series[0]["samples"][1]["txPacketDelta"], 10.0);
        assert_eq!(series[0]["samples"][1]["errorDelta"], 3.0);
    }

    #[test]
    fn quorum_parser_handles_local_marker_without_using_it_as_name() {
        let nodes = parse_quorum("Nodeid Votes Name\n1 1 node-a (local)\n");
        assert_eq!(nodes[0]["name"], "node-a");
        assert_eq!(nodes[0]["local"], true);
    }

    #[test]
    fn ipv4_cidr_normalization_requires_network_address() {
        assert_eq!(
            normalize_ipv4_cidr("192.168.10.0/24"),
            Some("192.168.10.0/24".to_string())
        );
        assert_eq!(normalize_ipv4_cidr("192.168.10.1/24"), None);
        assert_eq!(normalize_ipv4_cidr("192.168.10.0/33"), None);
        assert_eq!(normalize_ipv4_cidr("192.168.10.0"), None);
    }

    #[test]
    fn tailmox_state_requires_local_member_and_matching_configured_addresses() {
        let configured = vec![
            json!({"nodeid":"1","name":"node-a","ring0_addr":"100.64.0.1"})
                .as_object()
                .unwrap()
                .clone(),
            json!({"nodeid":"2","name":"node-b","ring0_addr":"100.64.0.2"})
                .as_object()
                .unwrap()
                .clone(),
        ];
        let path = std::env::temp_dir().join(format!(
            "tailmox-state-{}-{}.json",
            std::process::id(),
            current_timestamp()
        ));
        fs::write(
            &path,
            br#"{"cluster":{"name":"test-cluster"},"updatedAt":"now","members":[{"name":"node-a","status":"active","tailscaleIPv4":"100.64.0.1"},{"name":"node-b","status":"active","tailscaleIPv4":"192.0.2.2"}]}"#,
        )
        .unwrap();
        let state = tailmox_state(path.to_str().unwrap(), "node-a", &configured);
        let _ = fs::remove_file(path);

        assert_eq!(state["clusterName"], "test-cluster");
        assert_eq!(state["localStatus"], "active");
        assert_eq!(state["tailscaleConfiguredNodeCount"], 1);
        assert_eq!(state["active"], false);
        assert_eq!(state["status"], "attention");
        assert_eq!(
            state["detail"],
            "1 configured node(s) are not using Tailmox addresses"
        );
    }
}
