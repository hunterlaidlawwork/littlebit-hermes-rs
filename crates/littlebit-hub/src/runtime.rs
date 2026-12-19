//! Runtime lifecycle for the local llama-server: the core of `hub/runtime_mgr.py` — binary
//! resolution, state file (`hub/runtime_state.json`), model fit and launch flags
//! (`hardware.py: assess_model_fit`), spawn, `/health` probe, ownership-aware status
//! (ours vs foreign), stop and orphan reap, plus Android bridge status.

use crate::hardware;
use serde_json::{json, Value as Json};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub fn server_binary(project: &Path) -> PathBuf {
    if let Ok(b) = std::env::var("LITTLEBIT_BIN") {
        if !b.trim().is_empty() {
            return PathBuf::from(b);
        }
    }
    project.join("dist/linux-x86_64/llama-server")
}

/// `$LITTLEBIT_API_PORT`, else 11435. Read at call time.
pub fn default_port() -> u16 {
    std::env::var("LITTLEBIT_API_PORT").ok().and_then(|s| s.parse().ok()).unwrap_or(11435)
}

/// `$LITTLEBIT_ANDROID_PORT`, else 11436.
pub fn default_android_port() -> u16 {
    std::env::var("LITTLEBIT_ANDROID_PORT").ok().and_then(|s| s.parse().ok()).unwrap_or(11436)
}

pub fn state_file(project: &Path) -> PathBuf {
    project.join("hub/runtime_state.json")
}

fn load_state(project: &Path) -> Json {
    fs::read_to_string(state_file(project))
        .ok()
        .and_then(|t| serde_json::from_str::<Json>(&t).ok())
        .unwrap_or_else(|| json!({}))
}

fn save_state(project: &Path, st: &Json) {
    let p = state_file(project);
    if let Some(parent) = p.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = p.with_extension("tmp");
    let _ = fs::write(&tmp, serde_json::to_string_pretty(st).unwrap_or_default());
    let _ = fs::rename(&tmp, &p);
}

#[cfg(not(windows))]
pub fn pid_alive(pid: Option<i64>) -> bool {
    let Some(pid) = pid.filter(|p| *p > 0) else {
        return false;
    };
    Path::new(&format!("/proc/{pid}")).exists()
}

/// Windows liveness via `tasklist /FI "PID eq <pid>" /NH /FO CSV`. `tasklist` exits 0 and prints
/// an `INFO:` line when nothing matches, so the quoted PID field is compared instead.
#[cfg(windows)]
pub fn pid_alive(pid: Option<i64>) -> bool {
    let Some(pid) = pid.filter(|p| *p > 0) else {
        return false;
    };
    let filter = format!("PID eq {pid}");
    let Some(out) = hardware::run_tool("tasklist", &["/FI", &filter, "/NH", "/FO", "CSV"], 5000) else {
        return false;
    };
    let want = pid.to_string();
    out.lines().any(|line| {
        let line = line.trim();
        !line.starts_with("INFO:")
            && line.split(',').nth(1).map(|f| f.trim().trim_matches('"') == want).unwrap_or(false)
    })
}

/// Minimal HTTP GET against 127.0.0.1:port — enough for `/health` and `/v1/models`.
pub fn probe_http(port: u16, path: &str, timeout_ms: u64) -> Option<Json> {
    let addr = format!("127.0.0.1:{port}");
    let mut stream = TcpStream::connect_timeout(&addr.parse().ok()?, Duration::from_millis(timeout_ms)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(timeout_ms)));
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).ok()?;
    let mut buf = Vec::new();
    let _ = stream.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    let body = text.split("\r\n\r\n").nth(1)?;
    serde_json::from_str::<Json>(body.trim()).ok()
}

fn http_post_json(port: u16, path: &str, body: &Json, timeout_ms: u64) -> Option<Json> {
    let addr = format!("127.0.0.1:{port}");
    let mut stream = TcpStream::connect_timeout(&addr.parse().ok()?, Duration::from_millis(timeout_ms)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(timeout_ms)));
    let payload = serde_json::to_string(body).ok()?;
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        payload.len(),
        payload
    );
    stream.write_all(req.as_bytes()).ok()?;
    let mut buf = Vec::new();
    let _ = stream.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    let body = text.split("\r\n\r\n").nth(1)?;
    serde_json::from_str::<Json>(body.trim()).ok()
}

/// A tiny blocking chat call against the local llama-server (`/v1/chat/completions`).
pub fn chat_completion(port: u16, prompt: &str, max_tokens: u32) -> Json {
    let body = json!({
        "messages": [{"role": "user", "content": prompt}],
        "max_tokens": max_tokens,
        "temperature": 0
    });
    match http_post_json(port, "/v1/chat/completions", &body, 30000) {
        Some(v) => v,
        None => json!({"error": "llama-server did not answer (is it running?)"}),
    }
}

/// `_owns_port`: true only when the server this installation recorded is alive and its
/// recorded port is this one. A healthy endpoint alone never proves ownership.
pub fn owns_port(project: &Path, port: u16) -> bool {
    let st = load_state(project);
    let srv = &st["linux_server"];
    let pid = srv["pid"].as_i64();
    let rec_port = srv["port"].as_u64().map(|p| p as u16);
    pid_alive(pid) && rec_port.map(|p| p == port).unwrap_or(true)
}

/// Scan `models/` (recursively) for `.gguf` files, sorted by path.
pub fn scan_local_models(project: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>, depth: usize) {
        if depth > 6 {
            return;
        }
        let Ok(rd) = fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                walk(&p, out, depth + 1);
            } else if p.extension().map(|x| x == "gguf").unwrap_or(false) && p.is_file() {
                out.push(p);
            }
        }
    }
    let mut out = Vec::new();
    let models = std::env::var("LITTLEBIT_MODELS_DIR").map(PathBuf::from).unwrap_or_else(|_| project.join("models"));
    walk(&models, &mut out, 0);
    out.sort();
    out
}

/// `resolve_model_path`: an existing file path, else a name/filename/path match in `models/`,
/// else a case-insensitive filename substring match.
pub fn resolve_model(project: &Path, spec: &str) -> Option<PathBuf> {
    let p = PathBuf::from(spec);
    if p.is_file() {
        return Some(p);
    }
    let models = scan_local_models(project);
    let low = spec.to_lowercase();
    for m in &models {
        let name = m.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let filename = m.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let path_s = m.to_string_lossy().to_string();
        if spec == name || spec == filename || spec == path_s {
            return Some(m.clone());
        }
    }
    for m in &models {
        let filename = m.file_name().and_then(|s| s.to_str()).unwrap_or("").to_lowercase();
        if filename.contains(&low) {
            return Some(m.clone());
        }
    }
    let cand = models.first().and_then(|_| {
        let exact = project.join("models").join(spec);
        if exact.is_file() {
            Some(exact)
        } else {
            let g = project.join("models").join(format!("{spec}.gguf"));
            if g.is_file() {
                Some(g)
            } else {
                None
            }
        }
    });
    cand
}

/// `get_server_status`: what this installation started, and separately what is merely
/// answering on the port (`foreign` carries the model id it advertises).
pub fn get_server_status(project: &Path, port: Option<u16>) -> Json {
    let port = port.unwrap_or_else(default_port);
    let st = load_state(project);
    let srv = &st["linux_server"];
    let pid = srv["pid"].as_i64();
    let alive = pid_alive(pid);
    let owns = owns_port(project, port);
    let p = srv["port"].as_u64().map(|x| x as u16).unwrap_or(port);
    let health = probe_http(p, "/health", 2000);
    let models = probe_http(p, "/v1/models", 2000);
    let loaded: Vec<Json> = models
        .as_ref()
        .and_then(|m| m["data"].as_array().cloned())
        .map(|a| a.iter().filter_map(|m| m["id"].as_str().map(|s| json!(s))).collect())
        .unwrap_or_default();

    let mut foreign = false;
    let mut foreign_alias = String::new();
    let mut health_out = health;
    if health_out.is_some() && !owns {
        foreign = true;
        foreign_alias = loaded.first().and_then(|v| v.as_str()).unwrap_or("").to_string();
        health_out = None;
    }

    let android = &st["android_server"];
    let ap = android["port"].as_u64().map(|x| x as u16).unwrap_or_else(default_android_port);
    let android_health = probe_http(ap, "/health", 2000);
    let android_alive = pid_alive(android["pid"].as_i64());
    let s = |v: &Json, k: &str, d: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or(d).to_string();
    json!({
        "linux": {
            "running": owns,
            "foreign": foreign,
            "foreign_alias": foreign_alias,
            "pid": if alive { json!(pid) } else { Json::Null },
            "port": p,
            "base_url": format!("http://127.0.0.1:{p}/v1"),
            "model_path": s(srv, "model_path", ""),
            "draft_model_path": s(srv, "draft_model_path", ""),
            "alias": s(srv, "alias", ""),
            "flags": srv.get("flags").cloned().unwrap_or_else(|| json!({})),
            "health": health_out,
            "loaded_models": if owns { loaded } else { vec![] },
            "log_file": s(srv, "log_file", ""),
        },
        "s25_ultra_bridge": {
            "running": android_alive,
            "foreign": android_health.is_some() && !android_alive,
            "port": ap,
            "base_url": format!("http://127.0.0.1:{ap}/v1"),
            "model_name": s(android, "model_name", ""),
            "health": if android_alive { android_health } else { None },
        }
    })
}

/// Terminate `pid` (plus its children on Windows). Unix keeps the existing `kill` (SIGTERM,
/// escalated by `force_kill_pid`); Windows console processes ignore WM_CLOSE, so `taskkill /T /F`
/// is the only reliable stop.
#[cfg(not(windows))]
pub(crate) fn terminate_pid(pid: i64) {
    let _ = Command::new("kill").arg(pid.to_string()).status();
}

#[cfg(windows)]
fn system_tool(name: &str) -> PathBuf {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
    PathBuf::from(root).join("System32").join(format!("{name}.exe"))
}

#[cfg(windows)]
pub(crate) fn terminate_pid(pid: i64) {
    let _ = Command::new(system_tool("taskkill")).args(["/PID", &pid.to_string(), "/T", "/F"]).status();
}

/// Second escalation pass once the graceful window has elapsed.
#[cfg(not(windows))]
pub(crate) fn force_kill_pid(pid: i64) {
    let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
}

#[cfg(windows)]
pub(crate) fn force_kill_pid(pid: i64) {
    // `taskkill /T /F` is already the hard kill.
    terminate_pid(pid);
}

/// `_reap_port`: kill orphaned `llama-server` processes bound to `port`. Identity is checked
/// against `/proc/<pid>/exe`, so a shell whose command line merely mentions the port survives.
#[cfg(not(windows))]
pub fn reap_port(port: u16) -> bool {
    let Ok(rd) = fs::read_dir("/proc") else {
        return false;
    };
    let port_s = port.to_string();
    let mut killed = false;
    for e in rd.flatten() {
        let fname = e.file_name();
        let Some(pid) = fname.to_str().and_then(|s| s.parse::<i64>().ok()) else {
            continue;
        };
        let cmdline = match fs::read(format!("/proc/{pid}/cmdline")) {
            Ok(b) => b,
            Err(_) => continue,
        };
        let args: Vec<String> = cmdline
            .split(|b| *b == 0)
            .filter(|a| !a.is_empty())
            .map(|a| String::from_utf8_lossy(a).to_string())
            .collect();
        let has_port = args.windows(2).any(|w| w[0] == "--port" && w[1] == port_s)
            || args.iter().any(|a| a == &format!("--port={port_s}"));
        if !has_port {
            continue;
        }
        let exe_name = fs::read_link(format!("/proc/{pid}/exe"))
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
            .unwrap_or_default();
        if exe_name != "llama-server" {
            continue;
        }
        let _ = Command::new("kill").arg(pid.to_string()).status();
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(2500) && pid_alive(Some(pid)) {
            std::thread::sleep(Duration::from_millis(100));
        }
        if pid_alive(Some(pid)) {
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
        }
        killed = true;
    }
    killed
}

/// Windows: no `/proc` to inspect each process's exe and argv, so an orphan carrying `--port`
/// cannot be proven to be our `llama-server`; nothing is reaped here. Recorded servers are
/// still stopped by `stop_server` (`taskkill /T /F`).
#[cfg(windows)]
pub fn reap_port(port: u16) -> bool {
    let _ = port;
    false
}

/// `stop_server`: stop only the recorded process when its recorded port matches this one,
/// then reap an orphaned llama-server still bound to the port.
pub fn stop_server(project: &Path, port: Option<u16>) -> Json {
    let port = port.unwrap_or_else(default_port);
    let mut st = load_state(project);
    let srv = st["linux_server"].clone();
    let pid = srv["pid"].as_i64();
    let stopped_pid = same_port(&srv, port) && pid_alive(pid);
    if same_port(&srv, port) && pid_alive(pid) {
        if let Some(pid) = pid {
            terminate_pid(pid);
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(2500) && pid_alive(Some(pid)) {
                std::thread::sleep(Duration::from_millis(100));
            }
            if pid_alive(Some(pid)) {
                force_kill_pid(pid);
            }
        }
    }
    let reaped = reap_port(port);
    if reaped {
        std::thread::sleep(Duration::from_millis(400));
    }
    if let Some(o) = st.as_object_mut() {
        if same_port(&srv, port) {
            o.insert("linux_server".into(), json!({}));
        }
    }
    save_state(project, &st);
    json!({"ok": true, "stopped": stopped_pid || reaped, "pid": pid})
}

fn same_port(srv: &Json, port: u16) -> bool {
    match srv["port"].as_u64() {
        Some(p) => p as u16 == port,
        None => true,
    }
}

pub struct StartOpts {
    pub model: String,
    pub port: Option<u16>,
    pub host: String,
    pub alias: Option<String>,
    pub ngl: Option<i64>,
    pub threads: Option<i64>,
    pub ctx: Option<i64>,
    pub cache_type: Option<String>,
    pub draft_model: Option<String>,
    pub wait_ready_s: f64,
    pub force: bool,
}

impl Default for StartOpts {
    fn default() -> Self {
        StartOpts {
            model: String::new(),
            port: None,
            host: "127.0.0.1".into(),
            alias: None,
            ngl: None,
            threads: None,
            ctx: None,
            cache_type: None,
            draft_model: None,
            wait_ready_s: 30.0,
            force: false,
        }
    }
}

/// Total bytes of a GGUF, accounting for multi-shard files (`*-00001-of-0000N.gguf`).
fn model_total_bytes(model_path: &Path) -> u64 {
    let name = model_path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    if let Some(prefix) = name.split("-00001-of-").next() {
        if name.contains("-00001-of-") {
            let mut total = 0u64;
            if let Some(dir) = model_path.parent() {
                if let Ok(rd) = fs::read_dir(dir) {
                    for e in rd.flatten() {
                        let n = e.file_name().to_string_lossy().to_string();
                        if n.starts_with(&format!("{prefix}-")) && n.contains("-of-") && n.ends_with(".gguf") {
                            total += fs::metadata(e.path()).map(|m| m.len()).unwrap_or(0);
                        }
                    }
                }
            }
            if total > 0 {
                return total;
            }
        }
    }
    fs::metadata(model_path).map(|m| m.len()).unwrap_or(0)
}

/// Shared spawn path used by `start_server` and the multi-seat runtime: fit flags, process
/// group spawn, log file, optional single-server state record, readiness poll. `wait_ready_s
/// <= 0` spawns and checks only that the process is still alive after 50 ms (for fake runtimes
/// in tests, which do not serve `/health`).
fn spawn_core(project: &Path, model_path: &Path, opts: &StartOpts, port: u16, record_state: bool) -> Json {
    let linux_dev = hardware::detect_linux_host();
    let total_bytes = model_total_bytes(model_path);
    let lname = model_path.file_name().and_then(|s| s.to_str()).unwrap_or("").to_lowercase();
    let is_lb = lname.contains("littlebit");
    let fit = hardware::assess_model_fit(total_bytes, &linux_dev, is_lb, 0.0, 4096);
    let rec = &fit["recommended_flags"];
    let rec_ngl = rec["ngl"].as_i64().unwrap_or(0);
    let rec_threads = rec["threads"].as_i64().unwrap_or(0);
    let rec_ctx = rec["ctx"].as_i64().unwrap_or(4096);
    let rec_repack = rec["repack"].as_bool().unwrap_or(true);
    let rec_kv = rec["cache_type_k"].as_str().unwrap_or("q8_0").to_string();
    let fit_tier = fit["tier"].as_str().unwrap_or("").to_string();

    let is_massive_moe = ["qwen4", "a3b", "a4b", "a10b", "moe"].iter().any(|k| lname.contains(k))
        && (total_bytes as i64) > linux_dev.vram_free_mib * 1024 * 1024;

    let use_ngl = opts.ngl.unwrap_or(if is_massive_moe { 99 } else { rec_ngl });
    let mut use_threads = opts.threads.unwrap_or(rec_threads);
    if use_threads < 1 {
        use_threads = std::thread::available_parallelism().map(|n| n.get() as i64).unwrap_or(4);
    }
    let use_ctx = opts.ctx.unwrap_or(rec_ctx);
    let use_kv = opts.cache_type.clone().unwrap_or(rec_kv);
    let model_alias = opts
        .alias
        .clone()
        .unwrap_or_else(|| model_path.file_stem().and_then(|s| s.to_str()).unwrap_or("model").to_string());
    let mut wait_ready_s = opts.wait_ready_s;
    if total_bytes > 10 * 1024 * 1024 * 1024 && wait_ready_s < 120.0 {
        wait_ready_s = 120.0;
    }

    let mut args: Vec<String> = vec![
        "-m".into(),
        model_path.to_string_lossy().to_string(),
        "--alias".into(),
        model_alias.clone(),
        "--host".into(),
        opts.host.clone(),
        "--port".into(),
        port.to_string(),
        "-ngl".into(),
        use_ngl.to_string(),
        "-t".into(),
        use_threads.to_string(),
        "-c".into(),
        use_ctx.to_string(),
        "-ctk".into(),
        use_kv.clone(),
        "-ctv".into(),
        use_kv.clone(),
        "-fa".into(),
        "on".into(),
        "--jinja".into(),
        "--metrics".into(),
    ];
    if is_massive_moe {
        args.extend(["--cpu-moe", "--moe-cache-mib", "2048", "--fit", "on"].iter().map(|s| s.to_string()));
    }
    if !rec_repack {
        args.push("--no-repack".into());
    }
    let mut draft_path_str = String::new();
    if let Some(dm) = &opts.draft_model {
        if let Some(dp) = resolve_model(project, dm) {
            draft_path_str = dp.to_string_lossy().to_string();
            args.extend([
                "--model-draft".to_string(),
                draft_path_str.clone(),
                "--draft-max".to_string(),
                "8".to_string(),
                "-ngld".to_string(),
                use_ngl.to_string(),
            ]);
        }
    }
    let bin = server_binary(project);
    let mut cmd = Command::new(&bin);
    cmd.args(&args).stdin(Stdio::null());
    let log_dir = project.join("hub/logs");
    let _ = fs::create_dir_all(&log_dir);
    let log_file = log_dir.join(format!("llama-server-{port}.log"));
    let logf = fs::OpenOptions::new().create(true).append(true).open(&log_file).ok();
    match &logf {
        Some(f) => match (f.try_clone(), f.try_clone()) {
            (Ok(a), Ok(b)) => {
                cmd.stdout(Stdio::from(a)).stderr(Stdio::from(b));
            }
            _ => {
                cmd.stdout(Stdio::null()).stderr(Stdio::null());
            }
        },
        None => {
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return json!({"ok": false, "error": format!("spawn failed: {e}")}),
    };
    let pid = child.id() as i64;
    drop(child);
    let mut full_cmd: Vec<String> = vec![bin.to_string_lossy().to_string()];
    full_cmd.extend(args.iter().cloned());
    let started_at = littlebit_core::now_epoch();
    let flags = json!({
        "ngl": use_ngl, "threads": use_threads, "ctx": use_ctx,
        "kv_cache": use_kv, "flash_attn": true, "repack": rec_repack,
    });
    if record_state {
        let mut st = load_state(project);
        if let Some(o) = st.as_object_mut() {
            o.insert(
                "linux_server".into(),
                json!({
                    "pid": pid, "port": port, "host": opts.host,
                    "model_path": model_path.to_string_lossy(),
                    "draft_model_path": draft_path_str,
                    "alias": model_alias,
                    "cmd": full_cmd,
                    "flags": flags,
                    "fit_tier": fit_tier,
                    "log_file": log_file.to_string_lossy(),
                    "started_at": started_at,
                }),
            );
        }
        save_state(project, &st);
    }

    let mut health: Option<Json> = None;
    let ready = if wait_ready_s <= 0.0 {
        std::thread::sleep(Duration::from_millis(50));
        if !pid_alive(Some(pid)) {
            let tail = log_tail(&log_file);
            return json!({"ok": false, "error": "llama-server exited early", "log_tail": tail});
        }
        true
    } else {
        let deadline = Instant::now() + Duration::from_secs_f64(wait_ready_s.max(1.0));
        loop {
            if Instant::now() >= deadline {
                break;
            }
            if !pid_alive(Some(pid)) {
                let tail = log_tail(&log_file);
                return json!({"ok": false, "error": "llama-server exited early", "log_tail": tail});
            }
            health = probe_http(port, "/health", 1500);
            if health.as_ref().and_then(|h| h["status"].as_str()) == Some("ok") {
                break;
            }
            std::thread::sleep(Duration::from_millis(400));
        }
        health.as_ref().and_then(|h| h["status"].as_str()) == Some("ok")
    };
    if !ready {
        return json!({
            "ok": false,
            "error": format!("llama-server did not answer /health within {:.0}s", wait_ready_s),
            "pid": pid, "port": port, "log_tail": log_tail(&log_file)
        });
    }
    json!({
        "ok": true,
        "pid": pid,
        "base_url": format!("http://127.0.0.1:{port}/v1"),
        "alias": model_alias,
        "model_path": model_path.to_string_lossy(),
        "draft_model_path": draft_path_str,
        "fit": fit,
        "health": health.unwrap_or(Json::Null),
        "log_file": log_file.to_string_lossy(),
        "port": port,
        "host": opts.host,
        "started_at": started_at,
        "cmd": full_cmd,
        "flags": flags,
        "fit_tier": fit_tier,
    })
}

pub fn start_server(project: &Path, opts: &StartOpts) -> Json {
    let port = opts.port.unwrap_or_else(default_port);
    let Some(model_path) = resolve_model(project, &opts.model) else {
        return json!({"ok": false, "error": format!("Model not found locally: {}. Download it first with littlebit_download.", opts.model)});
    };
    let bin = server_binary(project);
    if !bin.is_file() {
        return json!({"ok": false, "error": format!("Runtime binary missing: {}", bin.display())});
    }
    if !opts.force && probe_http(port, "/health", 2000).is_some() && !owns_port(project, port) {
        let other = {
            let a = get_server_status(project, Some(port))["linux"]["foreign_alias"].as_str().unwrap_or("").to_string();
            if a.is_empty() {
                "an unidentified process".to_string()
            } else {
                a
            }
        };
        return json!({
            "ok": false,
            "error": format!("Port {port} is already served by {other}, which this installation did not start."),
            "hint": "Stop it first, choose another port (--port), or pass --force to replace it.",
            "port": port
        });
    }
    let _ = stop_server(project, Some(port));
    let res = spawn_core(project, &model_path, opts, port, true);
    if res["ok"] != json!(true) {
        return res;
    }
    json!({
        "ok": true,
        "pid": res["pid"],
        "base_url": res["base_url"],
        "alias": res["alias"],
        "model_path": res["model_path"],
        "draft_model_path": res["draft_model_path"],
        "fit": res["fit"],
        "health": res["health"],
        "log_file": res["log_file"],
    })
}

/// Spawn one server for the multi-seat runtime through the same spawn path as `start_server`,
/// without touching the single-server runtime state. `wait_ready_s <= 0` skips the `/health`
/// probe and only checks the child is alive (fake runtime binary in tests via `$LITTLEBIT_BIN`).
pub fn spawn_seat_server(
    project: &Path,
    model: &str,
    port: u16,
    host: &str,
    alias: Option<String>,
    wait_ready_s: f64,
) -> Json {
    let Some(model_path) = resolve_model(project, model) else {
        return json!({"ok": false, "error": format!("Model not found locally: {model}")});
    };
    let bin = server_binary(project);
    if !bin.is_file() {
        return json!({"ok": false, "error": format!("Runtime binary missing: {}", bin.display())});
    }
    let opts = StartOpts {
        model: model.to_string(),
        port: Some(port),
        host: host.to_string(),
        alias,
        wait_ready_s,
        ..Default::default()
    };
    spawn_core(project, &model_path, &opts, port, false)
}

fn log_tail(p: &Path) -> String {
    let t = fs::read_to_string(p).unwrap_or_default();
    let n = t.chars().count();
    t.chars().skip(n.saturating_sub(1200)).collect()
}

/// `benchmark_model`: run the LittleBit runtime's own `bench` on the model with the fit's ngl/threads.
pub fn benchmark_model(project: &Path, model: &str, ngl: Option<i64>, threads: Option<i64>) -> Json {
    let Some(model_path) = resolve_model(project, model) else {
        return json!({"ok": false, "error": format!("Model not found: {model}")});
    };
    let lb_bin = project.join("dist/linux-x86_64/littlebit");
    let dev = hardware::detect_linux_host();
    let size = fs::metadata(&model_path).map(|m| m.len()).unwrap_or(0);
    let fit = hardware::assess_model_fit(size, &dev, false, 0.0, 4096);
    let use_ngl = ngl.unwrap_or(fit["recommended_flags"]["ngl"].as_i64().unwrap_or(0));
    let use_threads = threads.unwrap_or(fit["recommended_flags"]["threads"].as_i64().unwrap_or(4));
    let args = vec![
        "bench".to_string(),
        model_path.to_string_lossy().to_string(),
        "-ngl".to_string(),
        use_ngl.to_string(),
        "-t".to_string(),
        use_threads.to_string(),
    ];
    let cmd_str = format!("{} {}", lb_bin.display(), args.join(" "));
    let out = Command::new(&lb_bin).args(&args).output();
    match out {
        Ok(o) => json!({
            "ok": o.status.success(),
            "cmd": cmd_str,
            "stdout": String::from_utf8_lossy(&o.stdout).trim(),
            "stderr": String::from_utf8_lossy(&o.stderr).trim(),
            "ngl": use_ngl,
            "threads": use_threads,
        }),
        Err(e) => json!({"ok": false, "cmd": cmd_str, "error": e.to_string()}),
    }
}

/// `hardware.py` report: both device profiles.
pub fn hardware() -> Json {
    hardware::detect_all_devices(false)
}

/// `android_status`: the S25 Ultra profile plus the binaries staged for it.
pub fn android_status(project: &Path) -> Json {
    let cpu_dir = project.join("dist/android-s25-ultra");
    let vk_dir = project.join("dist/android-s25-ultra-vulkan");
    let list = |d: &Path| -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(d)
            .map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect())
            .unwrap_or_default();
        v.sort();
        v
    };
    json!({
        "device": hardware::detect_s25_ultra(true).to_json(),
        "android_cpu_i8mm_bins": list(&cpu_dir),
        "android_vulkan_bins": list(&vk_dir),
        "cpu_dir": cpu_dir.to_string_lossy(),
        "vulkan_dir": vk_dir.to_string_lossy(),
    })
}
