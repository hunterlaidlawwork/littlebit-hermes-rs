//! Hardware profiler and launch auto-tuner: `hub/hardware.py` — Linux workstation and
//! Samsung Galaxy S25 Ultra device profiles, `assess_model_fit` (the memory tier and the
//! recommended llama-server flags), and `detect_all_devices`.

use serde_json::{json, Value as Json};
use std::path::Path;
use std::process::Command;

#[derive(Clone, Debug)]
pub struct DeviceProfile {
    pub id: String,
    pub name: String,
    pub os_kind: String,
    pub arch: String,
    pub cpu_model: String,
    pub physical_cores: i64,
    pub logical_cores: i64,
    pub recommended_threads: i64,
    pub isa_flags: Vec<String>,
    pub ram_total_mib: i64,
    pub ram_available_mib: i64,
    pub safe_ram_budget_mib: i64,
    pub gpu_name: String,
    pub vram_total_mib: i64,
    pub vram_free_mib: i64,
    pub vulkan_available: bool,
    pub storage_fast_gbps: f64,
    pub adb_connected: bool,
    pub adb_serial: String,
}

impl DeviceProfile {
    pub fn to_json(&self) -> Json {
        json!({
            "id": self.id,
            "name": self.name,
            "os_kind": self.os_kind,
            "arch": self.arch,
            "cpu_model": self.cpu_model,
            "physical_cores": self.physical_cores,
            "logical_cores": self.logical_cores,
            "recommended_threads": self.recommended_threads,
            "isa_flags": self.isa_flags,
            "ram_total_mib": self.ram_total_mib,
            "ram_available_mib": self.ram_available_mib,
            "safe_ram_budget_mib": self.safe_ram_budget_mib,
            "gpu_name": self.gpu_name,
            "vram_total_mib": self.vram_total_mib,
            "vram_free_mib": self.vram_free_mib,
            "vulkan_available": self.vulkan_available,
            "storage_fast_gbps": self.storage_fast_gbps,
            "adb_connected": self.adb_connected,
            "adb_serial": self.adb_serial,
        })
    }
}

fn read_trim(p: &str) -> Option<String> {
    std::fs::read_to_string(p).ok().map(|s| s.trim().to_string())
}

fn count_linux_physical_cores(logical: i64) -> (i64, i64) {
    let mut seen: std::collections::BTreeSet<(String, String)> = std::collections::BTreeSet::new();
    for i in 0..logical {
        let base = format!("/sys/devices/system/cpu/cpu{i}/topology");
        if let (Some(pkg), Some(core)) =
            (read_trim(&format!("{base}/physical_package_id")), read_trim(&format!("{base}/core_id")))
        {
            seen.insert((pkg, core));
        }
    }
    let phys = if seen.is_empty() { logical } else { seen.len() as i64 };
    (phys, logical)
}

#[cfg(not(windows))]
fn read_linux_cpu_info() -> (String, Vec<String>) {
    let mut model = String::new();
    let mut flags = Vec::new();
    if let Ok(txt) = std::fs::read_to_string("/proc/cpuinfo") {
        for line in txt.lines() {
            if let Some(v) = line.strip_prefix("model name") {
                if let Some((_, rest)) = v.split_once(':') {
                    model = rest.trim().to_string();
                }
            } else if let Some(v) = line.strip_prefix("flags") {
                if let Some((_, rest)) = v.split_once(':') {
                    let raw: std::collections::BTreeSet<&str> = rest.split_whitespace().collect();
                    for want in ["avx512f", "avx2", "fma", "f16c", "bmi2", "popcnt", "neon", "asimddp", "i8mm"] {
                        if raw.contains(want) {
                            flags.push(want.to_string());
                        }
                    }
                    break;
                }
            }
        }
    }
    if model.is_empty() {
        model = if cfg!(target_arch = "aarch64") { "aarch64 CPU".to_string() } else { "x86_64 CPU".to_string() };
    }
    (model, flags)
}

#[cfg(not(windows))]
fn read_linux_mem_mib() -> (i64, i64) {
    let mut total = 0i64;
    let mut avail = 0i64;
    if let Ok(txt) = std::fs::read_to_string("/proc/meminfo") {
        for line in txt.lines() {
            let mut it = line.split_whitespace();
            match it.next() {
                Some("MemTotal:") => {
                    total = it.next().and_then(|v| v.parse::<i64>().ok()).unwrap_or(0) / 1024;
                }
                Some("MemAvailable:") => {
                    avail = it.next().and_then(|v| v.parse::<i64>().ok()).unwrap_or(0) / 1024;
                }
                _ => {}
            }
        }
    }
    (total, avail)
}

/// Windows CPU model and ISA flags: `PROCESSOR_IDENTIFIER` (set by Windows, e.g.
/// "Intel64 Family 6 Model 158 Stepping 10, GenuineIntel") plus runtime x86 feature detection,
/// keeping the same flag names as the `/proc/cpuinfo` parser.
#[cfg(windows)]
fn read_linux_cpu_info() -> (String, Vec<String>) {
    let model = std::env::var("PROCESSOR_IDENTIFIER")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| if cfg!(target_arch = "aarch64") { "aarch64 CPU".to_string() } else { "x86_64 CPU".to_string() });
    let mut flags: Vec<String> = Vec::new();
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx512f") {
            flags.push("avx512f".to_string());
        }
        if std::arch::is_x86_feature_detected!("avx2") {
            flags.push("avx2".to_string());
        }
        if std::arch::is_x86_feature_detected!("fma") {
            flags.push("fma".to_string());
        }
        if std::arch::is_x86_feature_detected!("f16c") {
            flags.push("f16c".to_string());
        }
        if std::arch::is_x86_feature_detected!("bmi2") {
            flags.push("bmi2".to_string());
        }
        if std::arch::is_x86_feature_detected!("popcnt") {
            flags.push("popcnt".to_string());
        }
    }
    (model, flags)
}

/// Windows RAM: no `/proc/meminfo`; `wmic` gives total/free physical memory, and `(0, 0)` is the
/// same fallback the `/proc/meminfo` reader returns when the source is missing.
#[cfg(windows)]
fn read_linux_mem_mib() -> (i64, i64) {
    win_mem_mib().unwrap_or((0, 0))
}

/// Run a Windows system tool with a deadline; stdout on success, `None` on spawn failure,
/// non-zero exit or timeout (the child is killed on timeout).
#[cfg(windows)]
pub(crate) fn run_tool(program: &str, args: &[&str], timeout_ms: u64) -> Option<String> {
    use std::io::Read;
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stdout.read_to_string(&mut s);
        s
    });
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if start.elapsed() < Duration::from_millis(timeout_ms) => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let out = reader.join().unwrap_or_default();
    match status {
        Some(st) if st.success() && !out.trim().is_empty() => Some(out),
        _ => None,
    }
}

/// Physical RAM `(total, available)` in MiB via `wmic` (values are KB → MiB). `None` when
/// `wmic` is absent or fails (it is an optional component on newer Windows); callers keep
/// their existing missing-data fallback.
#[cfg(windows)]
pub(crate) fn win_mem_mib() -> Option<(i64, i64)> {
    let txt = run_tool("wmic", &["OS", "get", "TotalVisibleMemorySize,FreePhysicalMemory", "/Value"], 4000)?;
    let mut total = None;
    let mut avail = None;
    for line in txt.lines() {
        let line = line.trim();
        if let Some(v) = line.strip_prefix("TotalVisibleMemorySize=") {
            total = v.trim().parse::<i64>().ok().map(|kb| kb / 1024);
        } else if let Some(v) = line.strip_prefix("FreePhysicalMemory=") {
            avail = v.trim().parse::<i64>().ok().map(|kb| kb / 1024);
        }
    }
    Some((total?, avail?))
}

fn probe_nvidia_gpu() -> (String, i64, i64) {
    let Ok(out) = Command::new("nvidia-smi")
        .args(["--query-gpu=name,memory.total,memory.free", "--format=csv,noheader,nounits"])
        .output()
    else {
        return (String::new(), 0, 0);
    };
    if !out.status.success() {
        return (String::new(), 0, 0);
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let Some(first) = text.lines().next() else {
        return (String::new(), 0, 0);
    };
    let parts: Vec<&str> = first.split(',').collect();
    if parts.len() < 3 {
        return (String::new(), 0, 0);
    }
    let num = |s: &str| s.trim().parse::<f64>().ok().unwrap_or(0.0) as i64;
    (parts[0].trim().to_string(), num(parts[1]), num(parts[2]))
}

fn probe_vulkan() -> bool {
    Path::new("/usr/lib/x86_64-linux-gnu/libvulkan.so.1").exists() || command_exists("vulkaninfo")
}

fn command_exists(name: &str) -> bool {
    std::env::var_os("PATH").map(|paths| std::env::split_paths(&paths).any(|d| d.join(name).is_file())).unwrap_or(false)
}

/// `detect_linux_host`: cores, CPU model and ISA flags, RAM, NVIDIA VRAM and Vulkan.
pub fn detect_linux_host() -> DeviceProfile {
    let logical = std::thread::available_parallelism().map(|n| n.get() as i64).unwrap_or(4);
    let (phys, logical) = count_linux_physical_cores(logical);
    let (cpu_model, flags) = read_linux_cpu_info();
    let (ram_total, ram_avail) = read_linux_mem_mib();
    let (gpu_name, vram_total, vram_free) = probe_nvidia_gpu();
    let vulkan = probe_vulkan();
    let rec_threads = std::cmp::max(
        1,
        if phys >= 8 {
            phys - 2
        } else if phys >= 4 {
            phys - 1
        } else {
            phys
        },
    );
    let safe_ram = std::cmp::max(2048, (ram_avail as f64 * 0.80) as i64);
    DeviceProfile {
        id: "linux-host".into(),
        name: format!("Linux Workstation ({})", if gpu_name.is_empty() { &cpu_model } else { &gpu_name }),
        os_kind: "linux".into(),
        arch: std::env::consts::ARCH.to_string(),
        cpu_model,
        physical_cores: phys,
        logical_cores: logical,
        recommended_threads: rec_threads,
        isa_flags: flags,
        ram_total_mib: ram_total,
        ram_available_mib: ram_avail,
        safe_ram_budget_mib: safe_ram,
        gpu_name,
        vram_total_mib: vram_total,
        vram_free_mib: vram_free,
        vulkan_available: vulkan,
        storage_fast_gbps: 3.5,
        adb_connected: false,
        adb_serial: String::new(),
    }
}

/// `detect_s25_ultra`: the static Samsung Galaxy S25 Ultra profile, enriched via adb when a
/// device is attached.
pub fn detect_s25_ultra(probe_adb: bool) -> DeviceProfile {
    let mut p = DeviceProfile {
        id: "s25-ultra".into(),
        name: "Samsung Galaxy S25 Ultra (Snapdragon 8 Elite)".into(),
        os_kind: "android".into(),
        arch: "arm64-v8a".into(),
        cpu_model: "Qualcomm Snapdragon 8 Elite (2x4.47GHz + 6x3.53GHz Oryon)".into(),
        physical_cores: 8,
        logical_cores: 8,
        recommended_threads: 6,
        isa_flags: ["armv8.6-a", "neon", "dotprod", "fp16", "i8mm"].iter().map(|s| s.to_string()).collect(),
        ram_total_mib: 12288,
        ram_available_mib: 7600,
        safe_ram_budget_mib: 6800,
        gpu_name: "Qualcomm Adreno 830 (Vulkan 1.3)".into(),
        vram_total_mib: 6800,
        vram_free_mib: 6800,
        vulkan_available: true,
        storage_fast_gbps: 4.0,
        adb_connected: false,
        adb_serial: String::new(),
    };
    if !probe_adb || !command_exists("adb") {
        return p;
    }
    let Ok(out) = Command::new("adb").args(["devices"]).output() else {
        return p;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let serial = text.lines().skip(1).find_map(|line| {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 2 && parts[1] == "device" {
            Some(parts[0].to_string())
        } else {
            None
        }
    });
    let Some(serial) = serial else {
        return p;
    };
    p.adb_connected = true;
    p.adb_serial = serial.clone();
    if let Ok(o) = Command::new("adb").args(["-s", &serial, "shell", "getprop", "ro.product.model"]).output() {
        let model = String::from_utf8_lossy(&o.stdout).trim().to_string();
        if !model.is_empty() {
            p.name = format!("Android ADB ({model})");
        }
    }
    if let Ok(o) =
        Command::new("adb").args(["-s", &serial, "shell", "grep -E 'MemTotal|MemAvailable' /proc/meminfo"]).output()
    {
        let text = String::from_utf8_lossy(&o.stdout);
        for line in text.lines() {
            let mut it = line.split_whitespace();
            match it.next() {
                Some("MemTotal:") => {
                    if let Some(v) = it.next().and_then(|x| x.parse::<i64>().ok()) {
                        p.ram_total_mib = v / 1024;
                    }
                }
                Some("MemAvailable:") => {
                    if let Some(v) = it.next().and_then(|x| x.parse::<i64>().ok()) {
                        p.ram_available_mib = v / 1024;
                        p.safe_ram_budget_mib = std::cmp::max(1536, (p.ram_available_mib as f64 * 0.80) as i64);
                    }
                }
                _ => {}
            }
        }
    }
    p
}

/// `assess_model_fit`: which memory tier the model lands in on `device` and the launch flags
/// that tier calls for.
pub fn assess_model_fit(
    file_size_bytes: u64,
    device: &DeviceProfile,
    is_littlebit: bool,
    params_b: f64,
    ctx: i64,
) -> Json {
    let size_mib = file_size_bytes as f64 / (1024.0 * 1024.0);
    let params = if params_b > 0.0 { params_b } else { (1.0_f64).max(size_mib / 500.0) };
    let est_kv_mib = (64.0_f64).max(params * (ctx as f64 / 4096.0) * 32.0);
    let est_compute_mib = if size_mib > 1000.0 { 280.0 } else { 120.0 };
    let total_mib = size_mib + est_kv_mib + est_compute_mib;

    let (tier, label, ngl, kv_type, use_ctx, repack): (&str, String, i64, &str, i64, bool) = if device.os_kind
        == "linux"
    {
        let vram_budget = std::cmp::max(0, device.vram_free_mib - 550) as f64;
        if device.vulkan_available && total_mib <= vram_budget {
            ("full_gpu", "Fits 100% in RTX VRAM (blazing fast)".into(), 99, "f16", std::cmp::min(ctx, 4096), true)
        } else if device.vulkan_available
            && vram_budget >= 2048.0
            && total_mib <= vram_budget + device.safe_ram_budget_mib as f64
        {
            let frac = ((vram_budget - est_compute_mib) / size_mib.max(1.0)).clamp(0.15, 0.90);
            let layers_base = if params_b >= 60.0 {
                80.0
            } else if params_b >= 25.0 {
                48.0
            } else {
                36.0
            };
            let est_layers = crate::round_half_even(frac * layers_base) as i64;
            let ngl = std::cmp::max(1, est_layers);
            (
                "hybrid_gpu_cpu",
                format!("Hybrid Vulkan GPU (~{ngl} layers in VRAM) + AVX2 RAM"),
                ngl,
                if total_mib < device.safe_ram_budget_mib as f64 { "q8_0" } else { "q4_0" },
                std::cmp::min(ctx, 4096),
                true,
            )
        } else if total_mib <= device.safe_ram_budget_mib as f64 {
            ("cpu_ram", "Fits in System RAM (AVX2 CPU)".into(), 0, "q8_0", std::cmp::min(ctx, 4096), true)
        } else if size_mib <= device.ram_total_mib as f64 * 1.6 {
            let ngl = if device.vulkan_available && vram_budget > 2048.0 {
                std::cmp::max(0, (vram_budget / size_mib.max(1.0) * 40.0) as i64)
            } else {
                0
            };
            ("mmap_stream", "Large model — NVMe mmap streaming (--no-repack)".into(), ngl, "q4_0", 2048, false)
        } else {
            ("too_large", "Exceeds comfortable memory budget".into(), 0, "q4_0", 2048, false)
        }
    } else if total_mib <= device.safe_ram_budget_mib as f64 * 0.65 {
        ("phone_fast", "S25 Ultra Fast Resident (mmap + i8mm repack)".into(), 0, "q8_0", std::cmp::min(ctx, 4096), true)
    } else if total_mib <= device.safe_ram_budget_mib as f64 {
        ("phone_fit", "S25 Ultra Memory-Safe (--no-repack, Q8_0 KV)".into(), 0, "q8_0", std::cmp::min(ctx, 4096), false)
    } else if size_mib <= device.ram_total_mib as f64 * 0.95 {
        (
            "phone_ufs_stream",
            "S25 Ultra Massive UFS 4.0 Stream (--mmap --no-repack, Q4_0 KV)".into(),
            0,
            "q4_0",
            2048,
            false,
        )
    } else {
        ("too_large", "Too large for 12GB phone RAM".into(), 0, "q4_0", 1024, false)
    };

    json!({
        "fits": tier != "too_large",
        "tier": tier,
        "label": label,
        "size_mib": round1(size_mib),
        "est_total_mib": round1(total_mib),
        "recommended_flags": {
            "ngl": ngl,
            "threads": device.recommended_threads,
            "ctx": use_ctx,
            "cache_type_k": kv_type,
            "cache_type_v": kv_type,
            "flash_attn": true,
            "mmap": true,
            "repack": repack,
        },
        "is_littlebit": is_littlebit,
    })
}

fn round1(x: f64) -> f64 {
    crate::round_half_even(x * 10.0) / 10.0
}

/// `detect_all_devices`: both device profiles in one report.
pub fn detect_all_devices(probe_adb: bool) -> Json {
    json!({
        "linux": detect_linux_host().to_json(),
        "s25_ultra": detect_s25_ultra(probe_adb).to_json(),
    })
}

/// `hardware.py` as a CLI: print the device profiles as JSON.
pub fn hardware_report() -> Json {
    detect_all_devices(true)
}
