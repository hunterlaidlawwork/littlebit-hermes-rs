//! Multi-seat runtime: run several tiny models at once, each on its own free port, with
//! state in `<state_dir>/seats.json` (default `~/.local/share/littlebit/seats.json`).
//!
//! Seats are spawned through `runtime::spawn_seat_server`, which reuses the same fit flags,
//! process-group spawn and log file as `runtime start`, without touching the single-server
//! runtime state. For tests without a real `llama-server` or GGUF, point `$LITTLEBIT_BIN` at a
//! fake executable and pass `wait_ready_s = 0` to the API / `--wait-ready 0` to the CLI: the
//! seat is spawned and checked alive without probing `/health`.

use crate::runtime;
use serde_json::{json, Value as Json};
use std::collections::HashSet;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// Default port search starts here and walks upward for free ports.
pub const DEFAULT_SEAT_PORT: u16 = 8081;

#[derive(Clone, Debug)]
pub struct SeatSpec {
    pub name: String,
    pub model: String,
    pub port: Option<u16>,
}

#[derive(Clone, Debug)]
struct PlannedSeat {
    name: String,
    model: String,
    port: u16,
    model_path: Option<PathBuf>,
}

/// `$LITTLEBIT_DATA_DIR` if set, else `$XDG_DATA_HOME/littlebit`, else
/// `~/.local/share/littlebit`.
pub fn default_state_dir() -> PathBuf {
    if let Ok(d) = std::env::var("LITTLEBIT_DATA_DIR") {
        if !d.trim().is_empty() {
            return PathBuf::from(d);
        }
    }
    if let Ok(d) = std::env::var("XDG_DATA_HOME") {
        if !d.trim().is_empty() {
            return PathBuf::from(d).join("littlebit");
        }
    }
    let home = std::env::var("HOME").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from("."));
    home.join(".local/share/littlebit")
}

pub fn state_file(state_dir: &Path) -> PathBuf {
    state_dir.join("seats.json")
}

/// Parse `NAME=MODEL[:PORT]`. The model is a path (or a name resolvable under `models/`); a
/// trailing `:PORT` is split off only when it parses as a nonzero u16.
pub fn parse_seat_spec(spec: &str) -> Result<SeatSpec, String> {
    let Some((name_raw, model_raw)) = spec.split_once('=') else {
        return Err(format!("seat '{spec}' must be NAME=MODEL[:PORT]"));
    };
    let name = name_raw.trim().to_string();
    let model_raw = model_raw.trim();
    if name.is_empty() {
        return Err(format!("seat '{spec}' has an empty name"));
    }
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) {
        return Err(format!("seat name '{name}' may only contain letters, digits, '-', '_' and '.'"));
    }
    if model_raw.is_empty() {
        return Err(format!("seat '{name}' has an empty model path"));
    }
    let mut model = model_raw.to_string();
    let mut port: Option<u16> = None;
    if let Some((left, right)) = model_raw.rsplit_once(':') {
        if !left.is_empty() {
            if let Ok(p) = right.parse::<u16>() {
                if p == 0 {
                    return Err(format!("seat '{name}' port must be between 1 and 65535"));
                }
                model = left.to_string();
                port = Some(p);
            }
        }
    }
    if model.is_empty() {
        return Err(format!("seat '{name}' has an empty model path"));
    }
    Ok(SeatSpec { name, model, port })
}

fn load_seats(state_dir: &Path) -> Vec<Json> {
    std::fs::read_to_string(state_file(state_dir))
        .ok()
        .and_then(|t| serde_json::from_str::<Json>(&t).ok())
        .and_then(|v| v.get("seats").and_then(|s| s.as_array()).cloned())
        .unwrap_or_default()
}

fn save_seats(state_dir: &Path, seats: &[Json]) -> Result<(), String> {
    let p = state_file(state_dir);
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    let doc = json!({"seats": seats, "updated_at": littlebit_core::now_epoch()});
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(&doc).unwrap_or_default())
        .map_err(|e| format!("write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &p).map_err(|e| format!("rename {}: {e}", p.display()))
}

fn port_in_use(port: u16) -> bool {
    TcpListener::bind(("127.0.0.1", port)).is_err()
}

fn next_free_port(used: &mut HashSet<u16>, start: u16) -> Result<u16, String> {
    for p in start..=u16::MAX {
        if used.contains(&p) || port_in_use(p) {
            continue;
        }
        used.insert(p);
        return Ok(p);
    }
    Err(format!("no free TCP port available from {start} upward"))
}

#[cfg(not(windows))]
fn read_meminfo() -> Option<(i64, i64)> {
    let txt = std::fs::read_to_string("/proc/meminfo").ok()?;
    let mut total = None;
    let mut avail = None;
    for line in txt.lines() {
        let mut it = line.split_whitespace();
        match it.next() {
            Some("MemTotal:") => total = it.next().and_then(|v| v.parse::<i64>().ok()).map(|kb| kb / 1024),
            Some("MemAvailable:") => avail = it.next().and_then(|v| v.parse::<i64>().ok()).map(|kb| kb / 1024),
            _ => {}
        }
    }
    Some((total?, avail?))
}

/// Windows: no `/proc/meminfo`; read the same `(total, available)` MiB via the hardware probe,
/// or `None` when `wmic` is unavailable so `memory_check` keeps its "budget not verified" path.
#[cfg(windows)]
fn read_meminfo() -> Option<(i64, i64)> {
    crate::hardware::win_mem_mib()
}

fn read_nvidia() -> Option<(String, i64)> {
    let out = Command::new("nvidia-smi")
        .args(["--query-gpu=name,memory.total,memory.free", "--format=csv,noheader,nounits"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let first = text.lines().next()?;
    let parts: Vec<&str> = first.split(',').collect();
    if parts.len() < 3 {
        return None;
    }
    let free = parts[2].trim().parse::<i64>().ok()?;
    Some((parts[0].trim().to_string(), free))
}

/// Best-effort memory budget check for `--vram-mb`. Uses free GPU VRAM from `nvidia-smi` when
/// present, otherwise `MemAvailable` from `/proc/meminfo`; if neither is readable the budget is
/// left unverified with a clear note.
fn memory_check(vram_mb: u64) -> Json {
    let mem = read_meminfo();
    let ram_total = mem.map(|(t, _)| t);
    let ram_avail = mem.map(|(_, a)| a);
    let nv = read_nvidia();
    let vram_free = nv.as_ref().map(|(_, f)| *f);
    let (check_against, available) = if let Some(v) = vram_free {
        ("nvidia-smi vram_free", Some(v))
    } else if let Some(a) = ram_avail {
        ("proc_meminfo MemAvailable", Some(a))
    } else {
        ("unavailable", None)
    };
    let ok = match available {
        Some(a) => vram_mb as i64 <= a,
        None => true,
    };
    let note = match available {
        Some(a) if ok => format!("budget {vram_mb} MiB fits {check_against} ({a} MiB)"),
        Some(a) => format!("budget {vram_mb} MiB exceeds {check_against} ({a} MiB)"),
        None => "memory probes unavailable (no /proc/meminfo, no nvidia-smi); budget not verified".to_string(),
    };
    json!({
        "requested_mb": vram_mb,
        "ok": ok,
        "check_against": check_against,
        "available_mb": available,
        "ram_total_mb": ram_total,
        "ram_available_mb": ram_avail,
        "vram_name": nv.as_ref().map(|(n, _)| n.clone()),
        "vram_free_mb": vram_free,
        "note": note,
    })
}

fn plan_internal(
    state_dir: &Path,
    project: &Path,
    specs: &[String],
    _host: &str,
    vram_mb: Option<u64>,
) -> Result<(Vec<PlannedSeat>, Option<Json>), String> {
    if specs.is_empty() {
        return Err("at least one --seat NAME=MODEL[:PORT] is required".to_string());
    }
    let mut parsed: Vec<SeatSpec> = Vec::with_capacity(specs.len());
    let mut seen_names: HashSet<String> = HashSet::new();
    for spec in specs {
        let s = parse_seat_spec(spec)?;
        if !seen_names.insert(s.name.clone()) {
            return Err(format!("duplicate seat name '{}' in --seat arguments", s.name));
        }
        parsed.push(s);
    }
    let existing = load_seats(state_dir);
    let mut existing_names: HashSet<String> = HashSet::new();
    let mut used_ports: HashSet<u16> = HashSet::new();
    for s in &existing {
        if let Some(n) = s["name"].as_str() {
            existing_names.insert(n.to_string());
        }
        if let Some(p) = s["port"].as_u64() {
            used_ports.insert(p as u16);
        }
    }
    for s in &parsed {
        if existing_names.contains(&s.name) {
            return Err(format!(
                "seat '{}' already exists in {}; stop it first with `littlebit multi stop --name {}`",
                s.name,
                state_file(state_dir).display(),
                s.name
            ));
        }
    }
    // Explicit ports first: reject duplicates and busy ports.
    for s in &parsed {
        if let Some(p) = s.port {
            if used_ports.contains(&p) || port_in_use(p) {
                return Err(format!("port {p} for seat '{}' is already in use", s.name));
            }
            used_ports.insert(p);
        }
    }
    let mut planned: Vec<PlannedSeat> = Vec::with_capacity(parsed.len());
    for s in &parsed {
        let port = match s.port {
            Some(p) => p,
            None => next_free_port(&mut used_ports, DEFAULT_SEAT_PORT)?,
        };
        planned.push(PlannedSeat {
            name: s.name.clone(),
            model: s.model.clone(),
            port,
            model_path: runtime::resolve_model(project, &s.model),
        });
    }
    let mc = vram_mb.map(memory_check);
    Ok((planned, mc))
}

fn planned_json(seats: &[PlannedSeat], host: &str) -> Vec<Json> {
    seats
        .iter()
        .map(|s| {
            let exists = s.model_path.is_some();
            let resolved =
                s.model_path.as_ref().map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|| s.model.clone());
            json!({
                "name": s.name,
                "model": s.model,
                "model_path": resolved,
                "model_exists": exists,
                "port": s.port,
                "host": host,
                "url": format!("http://127.0.0.1:{}/v1", s.port),
            })
        })
        .collect()
}

/// `multi plan`: dry-run port assignment, seat validation and memory budget check. Missing
/// model files are reported (`model_exists: false`) rather than treated as an error.
pub fn plan(state_dir: &Path, project: &Path, specs: &[String], host: &str, vram_mb: Option<u64>) -> Json {
    match plan_internal(state_dir, project, specs, host, vram_mb) {
        Err(e) => json!({"ok": false, "error": e, "dry_run": true}),
        Ok((seats, mc)) => {
            let bin = runtime::server_binary(project);
            let feasible = mc.as_ref().map(|m| m["ok"] == json!(true)).unwrap_or(true);
            let mut warnings: Vec<String> = Vec::new();
            if let Some(m) = &mc {
                if m["ok"] == json!(false) {
                    warnings.push(m["note"].as_str().unwrap_or("memory budget exceeds available memory").to_string());
                }
            }
            if !bin.is_file() {
                warnings.push(format!("runtime binary missing: {}", bin.display()));
            }
            for s in &seats {
                if s.model_path.is_none() {
                    warnings.push(format!("model not found locally for seat '{}': {}", s.name, s.model));
                }
            }
            json!({
                "ok": true,
                "dry_run": true,
                "status": "planned",
                "state_file": state_file(state_dir).to_string_lossy(),
                "host": host,
                "seats": planned_json(&seats, host),
                "runtime_binary": bin.to_string_lossy(),
                "binary_present": bin.is_file(),
                "memory_check": mc,
                "feasible": feasible,
                "warnings": warnings,
            })
        }
    }
}

fn kill_pid(pid: i64) -> bool {
    if !runtime::pid_alive(Some(pid)) {
        return false;
    }
    runtime::terminate_pid(pid);
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(2500) && runtime::pid_alive(Some(pid)) {
        std::thread::sleep(Duration::from_millis(100));
    }
    if runtime::pid_alive(Some(pid)) {
        runtime::force_kill_pid(pid);
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(800) && runtime::pid_alive(Some(pid)) {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    true
}

/// `multi start`: validate everything first, then spawn each seat through the runtime's own
/// spawn path, record `seats.json`, and roll back every spawned process if any seat fails.
#[allow(clippy::too_many_arguments)]
pub fn start(
    state_dir: &Path,
    project: &Path,
    specs: &[String],
    host: &str,
    vram_mb: Option<u64>,
    dry_run: bool,
    wait_ready_s: f64,
) -> Json {
    let (seats, mc) = match plan_internal(state_dir, project, specs, host, vram_mb) {
        Ok(v) => v,
        Err(e) => return json!({"ok": false, "error": e}),
    };
    if let Some(m) = &mc {
        if m["ok"] == json!(false) {
            return json!({
                "ok": false,
                "error": m["note"].as_str().unwrap_or("memory budget exceeds available memory"),
                "memory_check": m,
            });
        }
    }
    if dry_run {
        let bin = runtime::server_binary(project);
        return json!({
            "ok": true,
            "status": "would_start",
            "dry_run": true,
            "state_file": state_file(state_dir).to_string_lossy(),
            "seats": planned_json(&seats, host),
            "runtime_binary": bin.to_string_lossy(),
            "binary_present": bin.is_file(),
            "memory_check": mc,
        });
    }
    for s in &seats {
        if s.model_path.is_none() {
            return json!({"ok": false, "error": format!("Model not found locally: {} (seat '{}')", s.model, s.name)});
        }
    }
    let bin = runtime::server_binary(project);
    if !bin.is_file() {
        return json!({"ok": false, "error": format!("Runtime binary missing: {}", bin.display())});
    }

    let mut existing = load_seats(state_dir);
    let mut spawned: Vec<Json> = Vec::with_capacity(seats.len());
    for s in &seats {
        if port_in_use(s.port) {
            rollback(&spawned);
            return json!({"ok": false, "error": format!("port {} for seat '{}' became busy before spawn", s.port, s.name)});
        }
        let res = runtime::spawn_seat_server(project, &s.model, s.port, host, None, wait_ready_s);
        if res["ok"] != json!(true) {
            if let Some(pid) = res["pid"].as_i64() {
                kill_pid(pid);
            }
            rollback(&spawned);
            return json!({
                "ok": false,
                "error": format!("seat '{}' failed to start: {}", s.name, res["error"].as_str().unwrap_or("unknown error")),
                "seat": s.name,
                "runtime": res,
            });
        }
        let pid = res["pid"].as_i64().unwrap_or(0);
        let model_path = res["model_path"].as_str().map(|x| x.to_string()).unwrap_or_else(|| s.model.clone());
        let alias = res["alias"].as_str().map(|x| x.to_string()).unwrap_or_else(|| "model".into());
        spawned.push(json!({
            "name": s.name,
            "model": s.model,
            "model_path": model_path,
            "port": s.port,
            "host": host,
            "pid": pid,
            "url": format!("http://127.0.0.1:{}/v1", s.port),
            "alias": alias,
            "started_at": res["started_at"].as_i64().unwrap_or_else(littlebit_core::now_epoch),
            "log_file": res["log_file"].as_str().unwrap_or(""),
        }));
    }
    existing.extend(spawned.iter().cloned());
    if let Err(e) = save_seats(state_dir, &existing) {
        rollback(&spawned);
        return json!({"ok": false, "error": format!("seat state save failed: {e}; spawned seats were stopped")});
    }
    json!({
        "ok": true,
        "status": "started",
        "dry_run": false,
        "state_file": state_file(state_dir).to_string_lossy(),
        "seats": spawned,
        "memory_check": mc,
    })
}

fn rollback(spawned: &[Json]) {
    for s in spawned {
        if let Some(pid) = s["pid"].as_i64() {
            let _ = kill_pid(pid);
        }
    }
}

/// `multi status`: recorded seats with live pid check (`up`/`status`), URL and `/health` probe
/// when the seat is up.
pub fn status(state_dir: &Path) -> Json {
    let seats = load_seats(state_dir);
    let mut out: Vec<Json> = Vec::with_capacity(seats.len());
    let mut up_count = 0usize;
    for s in &seats {
        let pid = s["pid"].as_i64();
        let alive = runtime::pid_alive(pid);
        let port = s["port"].as_u64().unwrap_or(0) as u16;
        let url = s["url"].as_str().map(|x| x.to_string()).unwrap_or_else(|| format!("http://127.0.0.1:{port}/v1"));
        let health = if alive && port > 0 { runtime::probe_http(port, "/health", 300) } else { None };
        if alive {
            up_count += 1;
        }
        let name = s["name"].as_str().unwrap_or("");
        let model = s["model"].as_str().unwrap_or("");
        out.push(json!({
            "name": name,
            "model": model,
            "model_path": s["model_path"].as_str().unwrap_or(model),
            "port": port,
            "pid": if alive { json!(pid) } else { s["pid"].clone() },
            "url": url,
            "up": alive,
            "status": if alive { "up" } else { "down" },
            "alias": s["alias"].as_str().unwrap_or(""),
            "started_at": s["started_at"].as_i64(),
            "log_file": s["log_file"].as_str().unwrap_or(""),
            "health": health,
        }));
    }
    json!({
        "ok": true,
        "state_file": state_file(state_dir).to_string_lossy(),
        "seats": out,
        "count": out.len(),
        "up_count": up_count,
    })
}

/// `multi stop [--name NAME]`: terminate matching seats gracefully (SIGTERM, then SIGKILL
/// after 2.5 s) and remove them from `seats.json`; removes the state file when none remain.
pub fn stop(state_dir: &Path, name: Option<&str>) -> Json {
    let seats = load_seats(state_dir);
    if seats.is_empty() {
        return if let Some(n) = name {
            json!({"ok": false, "error": format!("seat '{n}' not found (no seats recorded)")})
        } else {
            json!({"ok": true, "stopped": [], "remaining": 0, "state_file": state_file(state_dir).to_string_lossy()})
        };
    }
    let mut targets: Vec<&Json> = Vec::new();
    let mut remaining: Vec<Json> = Vec::new();
    for s in &seats {
        let matched = match name {
            Some(n) => s["name"].as_str() == Some(n),
            None => true,
        };
        if matched {
            targets.push(s);
        } else {
            remaining.push(s.clone());
        }
    }
    if let Some(n) = name {
        if targets.is_empty() {
            return json!({"ok": false, "error": format!("seat '{n}' not found")});
        }
    }
    let mut stopped: Vec<Json> = Vec::new();
    for s in targets {
        let pid = s["pid"].as_i64();
        let was_running = runtime::pid_alive(pid);
        let killed = pid.map(kill_pid).unwrap_or(false);
        stopped.push(json!({
            "name": s["name"].as_str().unwrap_or(""),
            "pid": pid,
            "port": s["port"].as_u64(),
            "was_running": was_running,
            "stopped": killed,
        }));
    }
    let sfile = state_file(state_dir);
    let removed_state = if remaining.is_empty() {
        let _ = std::fs::remove_file(&sfile);
        true
    } else {
        let _ = save_seats(state_dir, &remaining);
        false
    };
    json!({
        "ok": true,
        "stopped": stopped,
        "remaining": remaining.len(),
        "state_file": sfile.to_string_lossy(),
        "removed_state": removed_state,
    })
}
