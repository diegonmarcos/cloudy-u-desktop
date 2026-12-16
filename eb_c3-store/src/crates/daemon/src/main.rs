//! c3-stored: headless per-host pull agent. FETCH (registry digests, releases, generation), optional gated
//! DOWNLOAD (pre-pull by digest), REPORT to the c3 API over the mesh, and a short command poll so agents can
//! ask for fetch.now / download.prefetch. It never installs: the CI-gated deploy path owns INSTALL.
use c3_store_core::curl::{CurlHttp, Http};
use c3_store_core::cycle::*;
use c3_store_core::docker::DockerSock;
use c3_store_core::model::*;
use c3_store_core::registry::{creds_from_docker_config, FileCache};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

static LOG: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());

fn log(msg: &str) {
    let line = format!("{} {}", RealSys.now(), msg);
    println!("{}", line);
    if let Ok(mut l) = LOG.lock() {
        if l.len() >= 80 { l.pop_front(); }
        l.push_back(line);
    }
}

fn rss_kb() -> Option<u64> {
    std::fs::read_to_string("/proc/self/status").ok()?.lines().find(|l| l.starts_with("VmRSS:"))?.split_whitespace().nth(1)?.parse().ok()
}

fn load_config(path: &str) -> Result<Config, String> {
    let t = std::fs::read_to_string(path).map_err(|e| format!("config {}: {}", path, e))?;
    let c: Config = serde_json::from_str(&t).map_err(|e| format!("config json: {}", e))?;
    if c.schema != 1 { return Err(format!("unsupported config schema {}", c.schema)); }
    Ok(c)
}

fn expand(p: &str) -> String {
    match (p.strip_prefix("~/"), std::env::var("HOME")) { (Some(r), Ok(h)) => format!("{}/{}", h, r), _ => p.to_string() }
}

fn docker_creds(cfg: &Config) -> HashMap<String, (String, String)> {
    let path = expand(cfg.docker_config.as_deref().unwrap_or("~/.docker/config.json"));
    let mut m = HashMap::new();
    if let Ok(t) = std::fs::read_to_string(&path) {
        for reg in ["ghcr.io", "docker.io", "quay.io", "public.ecr.aws", "registry.gitlab.com"] {
            let key = if reg == "docker.io" { "https://index.docker.io/v1/" } else { reg };
            if let Some(c) = creds_from_docker_config(&t, key).or_else(|| creds_from_docker_config(&t, reg)) { m.insert(reg.to_string(), c); }
        }
    }
    m
}

fn post_json(http: &dyn Http, cfg: &Config, path: &str, body: &Value) -> Result<(), String> {
    let b = body.to_string();
    let mut last = String::from("no api base declared");
    for base in &cfg.api_bases {
        match http.request("POST", &format!("{}{}", base.trim_end_matches('/'), path), &[("Content-Type".into(), "application/json".into())], Some(b.as_bytes()), 20) {
            Ok(r) if (200..300).contains(&r.status) => return Ok(()),
            Ok(r) => last = format!("{} answered {}", base, r.status),
            Err(e) => last = format!("{}: {}", base, e),
        }
    }
    Err(last)
}

fn get_json(http: &dyn Http, cfg: &Config, path: &str) -> Result<Value, String> {
    let mut last = String::from("no api base declared");
    for base in &cfg.api_bases {
        match http.request("GET", &format!("{}{}", base.trim_end_matches('/'), path), &[], None, 15) {
            Ok(r) if r.status == 200 => return serde_json::from_slice(&r.body).map_err(|e| format!("json: {}", e)),
            Ok(r) => last = format!("{} answered {}", base, r.status),
            Err(e) => last = format!("{}: {}", base, e),
        }
    }
    Err(last)
}

fn write_state(cfg: &Config, r: &Report) {
    let dir = expand(&cfg.state_dir);
    let _ = std::fs::create_dir_all(&dir);
    let tmp = format!("{}/state.json.tmp", dir);
    if std::fs::write(&tmp, serde_json::to_vec(r).unwrap_or_default()).is_ok() { let _ = std::fs::rename(&tmp, format!("{}/state.json", dir)); }
}

fn with_health(mut r: Report, started: Instant) -> Report {
    r.health.rss_kb = rss_kb();
    r.health.uptime_s = started.elapsed().as_secs();
    r.health.etag_hits = r.items.iter().filter(|i| i.fetch.etag_hit).count() as u32;
    r.health.requests = r.items.len() as u32;
    r.health.log_tail = LOG.lock().map(|l| l.iter().rev().take(40).rev().cloned().collect()).unwrap_or_default();
    r
}

fn cycle_once(cfg: &Config, opts: &Opts, n: u64, prev: Option<&Report>, started: Instant, report: bool, http: &CurlHttp) -> Report {
    let docker = DockerSock { path: cfg.docker_socket.clone() };
    let mut cache = FileCache { dir: std::path::PathBuf::from(expand(&cfg.state_dir)).join("cache") };
    let mut engine = Engine { cfg, http, docker: &docker, sys: &RealSys, cache: &mut cache, rate: Default::default(), creds: docker_creds(cfg) };
    let host = cfg.host.clone();
    let mut last_progress = Instant::now() - Duration::from_secs(60);
    let rep = engine.run(opts, n, prev, &mut |p: &Report| {
        if report && last_progress.elapsed() >= Duration::from_secs(5) {
            last_progress = Instant::now();
            let _ = post_json(http, cfg, &format!("/stores/{}/state", host), &serde_json::to_value(with_health(p.clone(), started)).unwrap_or(Value::Null));
        }
    });
    let rep = with_health(rep, started);
    write_state(cfg, &rep);
    if report {
        match post_json(http, cfg, &format!("/stores/{}/state", cfg.host), &serde_json::to_value(&rep).unwrap_or(Value::Null)) {
            Ok(()) => log(&format!("cycle {} reported: {} items, {} events", n, rep.items.len(), rep.events.len())),
            Err(e) => log(&format!("cycle {} report failed: {}", n, e)),
        }
    }
    rep
}

fn handle_commands(cfg: &Config, http: &CurlHttp, prev: &mut Option<Report>, n: &mut u64, started: Instant) {
    let v = match get_json(http, cfg, &format!("/stores/{}/commands", cfg.host)) { Ok(v) => v, Err(_) => return };
    let cmds = v.get("commands").and_then(Value::as_array).cloned().unwrap_or_default();
    for c in cmds {
        let id = c.get("id").and_then(Value::as_str).unwrap_or("").to_string();
        let kind = c.get("kind").and_then(Value::as_str).unwrap_or("").to_string();
        let items: Vec<String> = c.get("items").and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
        if id.is_empty() { continue; }
        log(&format!("command {} {} items={:?}", id, kind, items));
        let (ok, detail) = match kind.as_str() {
            "fetch.now" => { *n += 1; let r = cycle_once(cfg, &Opts { only: items, force_download: vec![] }, *n, prev.as_ref(), started, true, http); *prev = Some(r); (true, "fetched and reported".to_string()) }
            "download.prefetch" => {
                if items.is_empty() { (false, "download.prefetch needs items".to_string()) } else {
                    *n += 1;
                    let r = cycle_once(cfg, &Opts { only: items.clone(), force_download: items }, *n, prev.as_ref(), started, true, http);
                    let summary = r.items.iter().map(|i| format!("{}:{}", i.id, i.download.state)).collect::<Vec<_>>().join(",");
                    *prev = Some(r);
                    (true, summary)
                }
            }
            k => (false, format!("unknown command kind {:?}", k)),
        };
        let _ = post_json(http, cfg, &format!("/stores/{}/commands/{}/result", cfg.host, id), &serde_json::json!({"ok": ok, "detail": detail}));
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let cmd = args.get(1).map(String::as_str).unwrap_or("help");
    let cfg_path = args.iter().position(|a| a == "--config").and_then(|i| args.get(i + 1)).cloned().unwrap_or_else(|| expand("~/.config/c3-store/config.json"));
    match cmd {
        "version" => println!("c3-stored {}", env!("CARGO_PKG_VERSION")),
        "once" => {
            let cfg = load_config(&cfg_path).unwrap_or_else(|e| { eprintln!("{}", e); std::process::exit(2) });
            let report = args.iter().any(|a| a == "--report");
            let r = cycle_once(&cfg, &Opts::default(), 1, None, Instant::now(), report, &CurlHttp::default());
            println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
        }
        "run" => {
            let cfg = load_config(&cfg_path).unwrap_or_else(|e| { eprintln!("{}", e); std::process::exit(2) });
            let http = CurlHttp::default();
            let started = Instant::now();
            log(&format!("c3-stored {} host={} items={} poll={}s", env!("CARGO_PKG_VERSION"), cfg.host, cfg.items.len(), cfg.poll_interval_s));
            let mut prev: Option<Report> = None;
            let mut n = 0u64;
            let mut next_cycle = Instant::now();
            loop {
                if Instant::now() >= next_cycle {
                    n += 1;
                    let r = cycle_once(&cfg, &Opts::default(), n, prev.as_ref(), started, true, &http);
                    prev = Some(r);
                    next_cycle = Instant::now() + Duration::from_secs(cfg.poll_interval_s.max(60));
                }
                handle_commands(&cfg, &http, &mut prev, &mut n, started);
                std::thread::sleep(Duration::from_secs(cfg.command_poll_s.max(5)));
            }
        }
        _ => {
            eprintln!("usage: c3-stored run|once [--report]|version [--config PATH]");
            std::process::exit(2);
        }
    }
}
