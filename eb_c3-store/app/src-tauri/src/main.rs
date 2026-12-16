// c3-store desktop app (Tauri 2): the window shows the factory-first store view (ui/index.html), the tray shows the overall state.
// Data: the local daemon's state.json first (local IPC), the c3 API over the mesh second (public bearer fallback). INSTALL is only ever
// requested through the API's gated path (store.install.request); the app builds and installs nothing itself.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use c3_store_core::curl::{CurlHttp, Http};
use c3_store_core::model::State;
use c3_store_core::notify::{derive_events, Notifier};
use c3_store_core::tray::*;
use serde_json::{json, Value};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::image::Image;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use tauri_plugin_notification::NotificationExt;

struct Shared {
    reports: Vec<Value>,
    hosts: Vec<HostSummary>,
    paused: bool,
    reachable: bool,
    source: String,
    notifier: Notifier,
    log: Vec<String>,
    counter: u64,
}
struct AppState(Mutex<Shared>);

fn now_s() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) }

fn bases() -> Vec<String> {
    std::env::var("C3_STORE_API").ok().map(|s| s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect())
        .unwrap_or_else(|| vec!["http://10.0.0.6:8081".into(), "http://cloudy-c3-api.mesh.diegonmarcos.com:8081".into(), "https://api.diegonmarcos.com/cloudy-c3-api".into()])
}

/// Bearer for the public route only, from the declared token path (never printed, never sent to a mesh base).
fn bearer() -> Option<String> {
    if let Ok(t) = std::env::var("C3_STORE_BEARER") { if !t.trim().is_empty() { return Some(t.trim().to_string()); } }
    let home = std::env::var("HOME").ok()?;
    std::fs::read_to_string(format!("{}/.config/c3-store/bearer", home)).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn headers_for(base: &str, json_body: bool) -> Vec<(String, String)> {
    let mut h = vec![];
    if base.starts_with("https://") { if let Some(b) = bearer() { h.push(("Authorization".to_string(), format!("Bearer {}", b))); } }
    if json_body { h.push(("Content-Type".to_string(), "application/json".to_string())); }
    h
}

fn api_get(path: &str) -> Result<Value, String> {
    let http = CurlHttp::default();
    let mut last = "no api base".to_string();
    for b in bases() {
        match http.request("GET", &format!("{}{}", b, path), &headers_for(&b, false), None, 15) {
            Ok(r) if r.status == 200 => return serde_json::from_slice(&r.body).map_err(|e| e.to_string()),
            Ok(r) => last = format!("{} answered {}", b, r.status),
            Err(e) => last = format!("{}: {}", b, e),
        }
    }
    Err(last)
}

fn mcp_call_inner(name: &str, args: Value) -> Result<Value, String> {
    let http = CurlHttp::default();
    let body = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}}).to_string();
    let mut last = "no api base".to_string();
    for b in bases() {
        match http.request("POST", &format!("{}/mcp/stores", b), &headers_for(&b, true), Some(body.as_bytes()), 40) {
            Ok(r) if r.status == 200 => {
                let v: Value = serde_json::from_slice(&r.body).map_err(|e| e.to_string())?;
                let text = v.pointer("/result/content/0/text").and_then(Value::as_str).ok_or("no tool text")?;
                return serde_json::from_str(text).map_err(|e| e.to_string());
            }
            Ok(r) => last = format!("{} answered {}", b, r.status),
            Err(e) => last = format!("{}: {}", b, e),
        }
    }
    Err(last)
}

fn parse_state(s: &str) -> State {
    match s { "current" => State::Current, "behind" => State::Behind, "downloading" => State::Downloading, "ready" => State::Ready, "error" => State::Error, _ => State::Unknown }
}

fn summarise(v: &Value) -> HostSummary {
    let s = |x: &Value, p: &str| x.pointer(p).and_then(Value::as_str).map(String::from);
    HostSummary {
        host: v["host"].as_str().unwrap_or("?").to_string(),
        stale: v["stale"].as_bool().unwrap_or(false),
        items: v["items"].as_array().cloned().unwrap_or_default().iter().map(|i| ItemBrief {
            id: s(i, "/id").unwrap_or_default(), name: s(i, "/name").unwrap_or_default(), state: parse_state(i["state"].as_str().unwrap_or("")),
            download_state: s(i, "/download/state").unwrap_or_default(), install_ready: i["install_ready"].as_bool().unwrap_or(false),
            running: s(i, "/running"), latest: s(i, "/latest"),
            error: if i["fetch"]["state"] == "error" { s(i, "/fetch/detail") } else { s(i, "/download/detail") },
        }).collect(),
    }
}

/// Local daemon first (same machine, no network), then the API for every reporting host.
fn collect() -> (Vec<Value>, bool, String) {
    let mut out: Vec<Value> = vec![];
    let mut source = String::new();
    if let Ok(home) = std::env::var("HOME") {
        if let Ok(t) = std::fs::read_to_string(format!("{}/.local/state/c3-store/state.json", home)) {
            if let Ok(v) = serde_json::from_str::<Value>(&t) { out.push(v); source.push_str("local daemon"); }
        }
    }
    let mut reachable = false;
    if let Ok(list) = api_get("/stores") {
        reachable = true;
        for h in list["hosts"].as_array().cloned().unwrap_or_default() {
            if h["reporting"] != true { continue; }
            let name = h["host"].as_str().unwrap_or("");
            if out.iter().any(|r| r["host"] == name) { continue; }
            if let Ok(r) = api_get(&format!("/stores/{}/state", name)) { out.push(r); }
        }
        if !source.is_empty() { source.push_str(" + "); }
        source.push_str("c3 API");
    }
    let any = reachable || !out.is_empty();
    (out, any, if source.is_empty() { "none".into() } else { source })
}

fn icon_for(kind: TrayKind) -> Image<'static> {
    let bytes: &[u8] = match kind {
        TrayKind::UpToDate => include_bytes!("../icons/tray-ok.png"),
        TrayKind::Updates => include_bytes!("../icons/tray-updates.png"),
        TrayKind::Downloading => include_bytes!("../icons/tray-downloading.png"),
        TrayKind::InstallPending => include_bytes!("../icons/tray-pending.png"),
        TrayKind::Failed => include_bytes!("../icons/tray-failed.png"),
        TrayKind::Paused => include_bytes!("../icons/tray-paused.png"),
        TrayKind::Offline => include_bytes!("../icons/tray-offline.png"),
    };
    Image::from_bytes(bytes).expect("embedded tray icon")
}

fn key(s: &mut Shared, what: &str) -> String { s.counter += 1; format!("app-{}-{}-{}", now_s(), s.counter, what) }

fn build_menu(app: &AppHandle, s: &Shared) -> tauri::Result<Menu<tauri::Wry>> {
    let model = tray_state(&s.hosts, s.paused, s.reachable);
    let head = MenuItem::with_id(app, "head", &model.tooltip, false, None::<&str>)?;
    let open = MenuItem::with_id(app, "open", "Open c3-store", true, None::<&str>)?;
    let check = MenuItem::with_id(app, "check", "Check now (fetch.now)", !s.paused, None::<&str>)?;
    let dl = MenuItem::with_id(app, "download_all", "Download all available", !s.paused, None::<&str>)?;
    let host_items: Vec<MenuItem<tauri::Wry>> = s.hosts.iter().enumerate().map(|(i, h)| MenuItem::with_id(app, format!("host:{}", i), host_line(h), false, None::<&str>)).collect::<Result<_, _>>()?;
    let host_refs: Vec<&dyn tauri::menu::IsMenuItem<tauri::Wry>> = host_items.iter().map(|m| m as &dyn tauri::menu::IsMenuItem<tauri::Wry>).collect();
    let hosts = Submenu::with_items(app, format!("Hosts ({})", s.hosts.len()), true, &host_refs)?;
    let pend = pending_installs(&s.hosts);
    let pend_items: Vec<MenuItem<tauri::Wry>> = pend.iter().take(25).map(|(h, i)| MenuItem::with_id(app, format!("install|{}|{}", h, i.id), format!("Install {} on {} ...", i.name, h), true, None::<&str>)).collect::<Result<_, _>>()?;
    let pend_refs: Vec<&dyn tauri::menu::IsMenuItem<tauri::Wry>> = pend_items.iter().map(|m| m as &dyn tauri::menu::IsMenuItem<tauri::Wry>).collect();
    let pending = Submenu::with_items(app, format!("Pending installs ({})", pend.len()), !pend.is_empty(), &pend_refs)?;
    let errs = last_errors(&s.hosts, 8);
    let err_items: Vec<MenuItem<tauri::Wry>> = errs.iter().enumerate().map(|(i, e)| MenuItem::with_id(app, format!("err:{}", i), e, false, None::<&str>)).collect::<Result<_, _>>()?;
    let err_refs: Vec<&dyn tauri::menu::IsMenuItem<tauri::Wry>> = err_items.iter().map(|m| m as &dyn tauri::menu::IsMenuItem<tauri::Wry>).collect();
    let errors = Submenu::with_items(app, format!("Last errors ({})", errs.len()), !errs.is_empty(), &err_refs)?;
    let pause = MenuItem::with_id(app, "pause", if s.paused { "Resume checks" } else { "Pause checks" }, true, None::<&str>)?;
    let auto_on = app.autolaunch().is_enabled().unwrap_or(false);
    let auto = MenuItem::with_id(app, "autostart", if auto_on { "Start at login: on (click to turn off)" } else { "Start at login: off (click to turn on)" }, true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let sep1 = PredefinedMenuItem::separator(app)?;
    let sep2 = PredefinedMenuItem::separator(app)?;
    Menu::with_items(app, &[&head, &sep1, &open, &check, &dl, &hosts, &pending, &errors, &sep2, &pause, &auto, &quit])
}

fn apply_tray(app: &AppHandle) {
    let st = app.state::<AppState>();
    let s = st.0.lock().unwrap();
    let model = tray_state(&s.hosts, s.paused, s.reachable);
    if let Some(tray) = app.tray_by_id("main") {
        let _ = tray.set_icon(Some(icon_for(model.kind)));
        let _ = tray.set_tooltip(Some(model.tooltip.clone()));
        if model.badge > 0 { let _ = tray.set_title(Some(model.badge.to_string())); } else { let _ = tray.set_title(None::<String>); }
        if let Ok(m) = build_menu(app, &s) { let _ = tray.set_menu(Some(m)); }
    }
}

fn snapshot(s: &Shared) -> Value {
    let m = tray_state(&s.hosts, s.paused, s.reachable);
    json!({"reports": s.reports, "paused": s.paused, "reachable": s.reachable, "source": s.source,
           "tray": {"kind": m.kind.icon_name(), "label": m.kind.label(), "badge": m.badge, "tooltip": m.tooltip}, "log": s.log})
}

fn refresh(app: &AppHandle) {
    let paused = app.state::<AppState>().0.lock().unwrap().paused;
    if paused { apply_tray(app); return; }
    let (reports, reachable, source) = collect();
    let hosts: Vec<HostSummary> = reports.iter().map(summarise).collect();
    let notices = {
        let st = app.state::<AppState>();
        let mut s = st.0.lock().unwrap();
        let events = derive_events(&s.hosts, &hosts);
        let n = s.notifier.decide(&events, now_s());
        s.reports = reports; s.hosts = hosts; s.reachable = reachable; s.source = source;
        let line = format!("{} refreshed: {} host(s), {} notice(s)", now_s(), s.hosts.len(), n.len());
        s.log.push(line);
        if s.log.len() > 200 { s.log.remove(0); }
        n
    };
    for n in notices { let _ = app.notification().builder().title(n.title).body(n.body).show(); }
    apply_tray(app);
    let snap = snapshot(&app.state::<AppState>().0.lock().unwrap());
    let _ = app.emit("c3-state", snap);
}

fn log_line(app: &AppHandle, l: String) {
    let st = app.state::<AppState>();
    let mut s = st.0.lock().unwrap();
    s.log.push(format!("{} {}", now_s(), l));
    if s.log.len() > 200 { s.log.remove(0); }
}

fn bulk(app: &AppHandle, tool: &str, only_behind: bool) {
    let jobs: Vec<(String, Vec<String>, String)> = {
        let st = app.state::<AppState>();
        let mut s = st.0.lock().unwrap();
        let hosts = s.hosts.clone();
        hosts.iter().filter(|h| !h.items.is_empty()).map(|h| {
            let ids: Vec<String> = h.items.iter().filter(|i| !only_behind || i.state == State::Behind).map(|i| i.id.clone()).collect();
            (h.host.clone(), ids, key(&mut s, tool))
        }).filter(|(_, ids, _)| !only_behind || !ids.is_empty()).collect()
    };
    for (host, ids, k) in jobs {
        let args = if only_behind { json!({"host": host, "items": ids, "idempotency_key": k}) } else { json!({"host": host, "idempotency_key": k}) };
        let r = mcp_call_inner(tool, args);
        log_line(app, format!("{} {} -> {}", tool, host, r.map(|v| if v["ok"] == true { "queued".to_string() } else { v["error"]["message"].as_str().unwrap_or("refused").to_string() }).unwrap_or_else(|e| e)));
    }
}

fn request_install(app: &AppHandle, host: String, item: String) {
    let app2 = app.clone();
    app.dialog().message(format!("Request install of {} on {} through the CI-gated deploy path?\nDisk headroom, consent, provenance and newest-wins lanes still apply.", item, host))
        .title("c3-store: confirm install").kind(MessageDialogKind::Warning).buttons(MessageDialogButtons::OkCancel)
        .show(move |ok| {
            if !ok { return; }
            let k = { let st = app2.state::<AppState>(); let mut s = st.0.lock().unwrap(); key(&mut s, "install") };
            let r = mcp_call_inner("store.install.request", json!({"host": host, "item": item, "consent": item == "home-manager", "idempotency_key": k}));
            let (title, body) = match &r {
                Ok(v) if v["ok"] == true => ("c3-store: install requested".to_string(), format!("{}/{}: {}", host, item, v["run_url"].as_str().unwrap_or("dispatched"))),
                Ok(v) => ("c3-store: install refused".to_string(), format!("{}/{}: {}", host, item, v["error"]["message"].as_str().unwrap_or("refused"))),
                Err(e) => ("c3-store: install failed".to_string(), format!("{}/{}: {}", host, item, e)),
            };
            log_line(&app2, format!("install {}/{}: {}", host, item, body));
            let _ = app2.notification().builder().title(title).body(body).show();
        });
}

#[tauri::command]
fn get_state(state: tauri::State<AppState>) -> Value { snapshot(&state.0.lock().unwrap()) }

#[tauri::command]
async fn refresh_now(app: AppHandle) -> Value {
    let a = app.clone();
    let _ = tauri::async_runtime::spawn_blocking(move || refresh(&a)).await;
    snapshot(&app.state::<AppState>().0.lock().unwrap())
}

#[tauri::command]
async fn mcp_call(app: AppHandle, name: String, args: Value) -> Result<Value, String> {
    log_line(&app, format!("mcp {} {}", name, args.to_string().chars().take(160).collect::<String>()));
    let r = tauri::async_runtime::spawn_blocking(move || mcp_call_inner(&name, args)).await.map_err(|e| e.to_string())?;
    if let Err(e) = &r { log_line(&app, format!("mcp error: {}", e)); }
    r
}

#[tauri::command]
fn set_paused(app: AppHandle, paused: bool) -> Value {
    app.state::<AppState>().0.lock().unwrap().paused = paused;
    apply_tray(&app);
    snapshot(&app.state::<AppState>().0.lock().unwrap())
}

fn show_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") { let _ = w.show(); let _ = w.unminimize(); let _ = w.set_focus(); }
}

fn main() {
    let hidden = std::env::args().any(|a| a == "--hidden");
    tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_autostart::init(MacosLauncher::LaunchAgent, Some(vec!["--hidden"])))
        .manage(AppState(Mutex::new(Shared { reports: vec![], hosts: vec![], paused: false, reachable: false, source: "none".into(), notifier: Notifier::new(3, 60), log: vec![], counter: 0 })))
        .invoke_handler(tauri::generate_handler![get_state, refresh_now, mcp_call, set_paused])
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event { api.prevent_close(); let _ = window.hide(); }
        })
        .setup(move |app| {
            let handle = app.handle().clone();
            // run at login on desktops: on the first start the autostart entry is enabled once
            let first = app.path().app_config_dir().ok().map(|d| d.join("autostart-initialised"));
            if let Some(f) = &first {
                if !f.exists() { let _ = app.autolaunch().enable(); let _ = std::fs::create_dir_all(f.parent().unwrap()); let _ = std::fs::write(f, "1"); }
            }
            let menu = {
                let st = handle.state::<AppState>();
                let s = st.0.lock().unwrap();
                build_menu(&handle, &s)?
            };
            TrayIconBuilder::with_id("main")
                .icon(icon_for(TrayKind::Offline))
                .tooltip("c3-store: starting")
                .menu(&menu)
                .on_menu_event(|app, event| {
                    let id = event.id().as_ref().to_string();
                    let app = app.clone();
                    match id.as_str() {
                        "open" => show_window(&app),
                        "check" => { std::thread::spawn(move || { bulk(&app, "store.fetch.now", false); refresh(&app); }); }
                        "download_all" => { std::thread::spawn(move || { bulk(&app, "store.download.prefetch", true); refresh(&app); }); }
                        "pause" => { let p = !app.state::<AppState>().0.lock().unwrap().paused; app.state::<AppState>().0.lock().unwrap().paused = p; apply_tray(&app); }
                        "autostart" => { let on = app.autolaunch().is_enabled().unwrap_or(false); let _ = if on { app.autolaunch().disable() } else { app.autolaunch().enable() }; apply_tray(&app); }
                        "quit" => app.exit(0),
                        other if other.starts_with("install|") => {
                            let mut p = other.splitn(3, '|').skip(1);
                            if let (Some(h), Some(i)) = (p.next(), p.next()) { request_install(&app, h.to_string(), i.to_string()); }
                        }
                        _ => {}
                    }
                })
                .on_tray_icon_event(|tray, event| {
                    if let tauri::tray::TrayIconEvent::Click { button: tauri::tray::MouseButton::Left, button_state: tauri::tray::MouseButtonState::Up, .. } = event { show_window(tray.app_handle()); }
                })
                .build(app)?;
            if hidden { if let Some(w) = app.get_webview_window("main") { let _ = w.hide(); } }
            std::thread::spawn(move || loop {
                refresh(&handle);
                std::thread::sleep(Duration::from_secs(60));
            });
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("c3-store app");
}
