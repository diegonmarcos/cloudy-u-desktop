//! One poll cycle: FETCH (registry digests, releases, generation), DOWNLOAD (gated pre-pull by digest) and the
//! per-item state. INSTALL is never performed here: it stays on the CI-gated deploy path.
use crate::curl::Http;
use crate::docker::Docker;
use crate::image::*;
use crate::model::*;
use crate::registry::*;
use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const INSTALL_NOTE: &str = "install stays on the CI-gated deploy path (disk headroom, consent, provenance, newest-wins lanes)";
const MB: u64 = 1024 * 1024;
const GB: u64 = 1024 * MB;

pub trait Sys {
    fn now(&self) -> u64;
    fn free_bytes(&self, path: &str) -> Option<u64>;
    fn read_file(&self, path: &str) -> Option<String>;
    fn read_link(&self, path: &str) -> Option<String>;
    /// (file name, link target, mtime) of every symlink in a directory
    fn list_links(&self, dir: &str) -> Vec<(String, String, u64)>;
}

pub struct RealSys;
impl Sys for RealSys {
    fn now(&self) -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) }
    fn free_bytes(&self, path: &str) -> Option<u64> {
        let o = std::process::Command::new("df").args(["-Pk", path]).output().ok()?;
        parse_df(&String::from_utf8_lossy(&o.stdout))
    }
    fn read_file(&self, path: &str) -> Option<String> { std::fs::read_to_string(path).ok() }
    fn read_link(&self, path: &str) -> Option<String> { std::fs::read_link(path).ok().map(|p| p.to_string_lossy().into_owned()) }
    fn list_links(&self, dir: &str) -> Vec<(String, String, u64)> {
        let mut v = vec![];
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let p = e.path();
                if let (Ok(t), Ok(md)) = (std::fs::read_link(&p), std::fs::symlink_metadata(&p)) {
                    let m = md.modified().ok().and_then(|m| m.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
                    v.push((e.file_name().to_string_lossy().into_owned(), t.to_string_lossy().into_owned(), m));
                }
            }
        }
        v
    }
}

/// Throttle: emit when nothing was emitted yet or the last emit is at least `every` ago.
pub fn should_emit(since_last: Option<Duration>, every: Duration) -> bool {
    match since_last { None => true, Some(d) => d >= every }
}

/// A pull may run until `max` has passed.
pub fn within_deadline(elapsed: Duration, max: Duration) -> bool {
    elapsed < max
}

/// `df -Pk` output -> available bytes.
pub fn parse_df(out: &str) -> Option<u64> {
    let line = out.lines().nth(1)?;
    let kb: u64 = line.split_whitespace().nth(3)?.parse().ok()?;
    Some(kb * 1024)
}

/// May this pull happen? Never bypassed: size cap and disk headroom apply to forced prefetches too.
pub fn download_gate(cfg: &Config, forced: bool, size: Option<u64>, free: Option<u64>) -> Result<(), String> {
    if !cfg.predownload && !forced { return Err("pre-download is not enabled for this host".into()); }
    let size = size.ok_or_else(|| "download size unknown".to_string())?;
    if size > cfg.max_download_mb * MB { return Err(format!("{} MB exceeds the {} MB per-item cap", size / MB, cfg.max_download_mb)); }
    let free = free.ok_or_else(|| "free disk space unknown".to_string())?;
    if free.saturating_sub(size) < cfg.min_free_gb * GB {
        return Err(format!("disk headroom: {} GB free, {} MB needed, {} GB must remain", free / GB, size / MB, cfg.min_free_gb));
    }
    Ok(())
}

#[derive(Debug, Clone, Default)]
pub struct Opts {
    /// item ids to pre-pull even when predownload is off (download.prefetch); gates still apply
    pub force_download: Vec<String>,
    /// restrict the cycle to these item ids (empty = all)
    pub only: Vec<String>,
}

pub struct Engine<'a> {
    pub cfg: &'a Config,
    pub http: &'a dyn Http,
    pub docker: &'a dyn Docker,
    pub sys: &'a dyn Sys,
    pub cache: &'a mut dyn Cache,
    pub rate: RateGuard,
    pub creds: HashMap<String, (String, String)>,
}

fn stage_ok(now: u64, hit: bool) -> Stage { Stage { state: "ok".into(), at: Some(now), detail: None, etag_hit: hit } }
fn stage_err(now: u64, e: String) -> Stage { Stage { state: "error".into(), at: Some(now), detail: Some(e), etag_hit: false } }

impl<'a> Engine<'a> {
    fn blank(&self, id: &str, name: &str, kind: &str, image: Option<String>) -> ItemReport {
        ItemReport { id: id.into(), name: name.into(), kind: kind.into(), image, state: State::Unknown, running: None, latest: None,
            fetch: Stage { state: "none".into(), ..Default::default() }, download: DownloadStage { state: "none".into(), ..Default::default() },
            install_ready: false, install_note: INSTALL_NOTE.into(), verify_ok: None, extra: None }
    }

    fn finish(&self, mut it: ItemReport, fetch_ok: bool, local_has_latest: bool) -> ItemReport {
        it.state = classify(&ClassifyIn { fetch_ok, running: it.running.as_deref(), latest: it.latest.as_deref(), downloading: it.download.state == "running", local_has_latest });
        it.verify_ok = match (&it.running, &it.latest, fetch_ok) { (Some(r), Some(l), true) => Some(r == l), _ => None };
        it.install_ready = matches!(it.state, State::Behind | State::Ready) && it.kind != "release";
        it
    }

    /// Container / image item. `prog` receives the item while a pull is running.
    pub fn eval_image(&mut self, id: &str, name: &str, kind: &str, image: &str, running_ref: RunningRef, forced: bool, prog: &mut dyn FnMut(&ItemReport)) -> ItemReport {
        let now = self.sys.now();
        let mut it = self.blank(id, name, kind, Some(image.to_string()));
        let img = match ImageRef::parse(image) { Ok(i) => i, Err(e) => { it.fetch = stage_err(now, e); return self.finish(it, false, false); } };
        // running digest (what the host runs now)
        let (running, note) = match &running_ref {
            RunningRef::Container(c) => match self.docker.container_image_id(c) {
                Ok(Some(iid)) => running_from_image(self.docker.image_repo_digests(&iid), &img),
                Ok(None) => (None, "container is not present on this host".to_string()),
                Err(e) => (None, format!("docker: {}", e)),
            },
            RunningRef::LocalImage(r) => match self.docker.image_repo_digests(r) {
                Ok(None) => (None, "image is not retained locally".to_string()),
                other => running_from_image(other, &img),
            },
        };
        it.running = running;
        if it.running.is_none() { it.extra = Some(serde_json::json!({"running_note": note})); }
        // FETCH
        let mut reg = Registry::new(self.http, self.creds.clone());
        let fetched = reg.latest_digest(&img, self.cache, now);
        let (latest, hit) = match fetched { Ok(x) => x, Err(e) => { it.fetch = stage_err(now, e); return self.finish(it, false, false); } };
        it.fetch = stage_ok(now, hit);
        it.latest = Some(latest.clone());
        if it.running.as_deref() == Some(latest.as_str()) { return self.finish(it, true, true); }
        // is the newest build already on disk?
        let by_digest = format!("{}@{}", img.name(), latest);
        let mut local = matches!(self.docker.image_repo_digests(&by_digest), Ok(Some(_)));
        if !local && it.running.is_some() && !img.pinned() {
            let size = reg.pull_size(&img, &latest, &self.cfg.arch).ok();
            it.download.size_bytes = size;
            let want = self.cfg.predownload || forced;
            if want {
                match download_gate(self.cfg, forced, size, self.sys.free_bytes(&self.cfg.disk_path)) {
                    Err(e) => { it.download.state = "skipped".into(); it.download.detail = Some(e); it.download.at = Some(now); }
                    Ok(()) => {
                        let auth = self.creds.get(&img.registry).cloned();
                        let mut pp = PullProgress::default();
                        let mut last: Option<Instant> = None;
                        it.download.state = "running".into();
                        it.download.bytes_total = size.unwrap_or(0);
                        it.state = State::Downloading;
                        prog(&it);
                        let started = Instant::now();
                        let res = self.docker.pull(&img.name(), &latest, auth, &mut |l| {
                            pp.feed(l);
                            if should_emit(last.map(|l| l.elapsed()), Duration::from_secs(5)) {
                                last = Some(Instant::now());
                                let mut p = it.clone();
                                p.state = State::Downloading;
                                let (c, t) = pp.bytes();
                                p.download.bytes_done = c; p.download.bytes_total = t.max(p.download.bytes_total); p.download.percent = pp.percent();
                                prog(&p);
                            }
                            within_deadline(started.elapsed(), Duration::from_secs(1800))
                        });
                        let (c, t) = pp.bytes();
                        it.download.bytes_done = c;
                        it.download.bytes_total = t.max(it.download.bytes_total);
                        it.download.at = Some(self.sys.now());
                        match (res, pp.error.clone()) {
                            (Ok(()), None) => {
                                local = matches!(self.docker.image_repo_digests(&by_digest), Ok(Some(_)));
                                it.download.state = if local { "done".into() } else { "failed".into() };
                                it.download.percent = if local { 100 } else { pp.percent() };
                                if local { it.download.bytes_done = it.download.bytes_total; }
                                if !local { it.download.detail = Some("pull finished but the digest is not present locally".into()); }
                            }
                            (Err(e), _) | (_, Some(e)) => { it.download.state = "failed".into(); it.download.detail = Some(e); }
                        }
                    }
                }
            } else {
                it.download.detail = Some("pre-download is not enabled for this host".into());
            }
        }
        if local { it.download.state = if it.download.state == "none" { "done".into() } else { it.download.state.clone() }; it.download.percent = 100; }
        self.finish(it, true, local)
    }

    pub fn eval_hm(&mut self, hm: &HmCatalog, host: &str, forced: bool, prog: &mut dyn FnMut(&ItemReport)) -> ItemReport {
        let mut it = self.eval_image("home-manager", &format!("home-manager generation ({})", host), "home-manager", &hm.image, RunningRef::LocalImage(hm.image.clone()), forced, prog);
        let link = self.sys.read_link(&hm.profile_link);
        let gen = link.as_deref().and_then(parse_generation);
        let note = it.extra.as_ref().and_then(|e| e.get("running_note").cloned());
        it.extra = Some(serde_json::json!({"generation": gen, "profile_link": link, "running_note": note, "note": if it.running.is_none() { "built image is not retained locally; the running digest cannot be read, only the generation number" } else { "" }}));
        it
    }

    pub fn eval_release(&mut self, w: &ReleaseWatch) -> ItemReport {
        let now = self.sys.now();
        let mut it = self.blank(&w.id, &w.name, "release", Some(format!("github.com/{}", w.repo)));
        it.running = w.running_file.as_ref().and_then(|f| self.sys.read_file(f)).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).or_else(|| w.running_tag.clone());
        let token = self.cfg.github_token_file.as_ref().and_then(|f| self.sys.read_file(f)).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        match latest_release(self.http, &w.repo, &w.tag_prefix, self.cache, &mut self.rate, now, token.as_deref()) {
            Ok((r, hit)) => { it.fetch = stage_ok(now, hit); it.latest = Some(r.tag); self.finish(it, true, false) }
            Err(e) => { it.fetch = stage_err(now, e); self.finish(it, false, false) }
        }
    }

    pub fn run(&mut self, opts: &Opts, cycle: u64, prev: Option<&Report>, progress: &mut dyn FnMut(&Report)) -> Report {
        let t0 = Instant::now();
        let mut done: Vec<ItemReport> = vec![];
        let cfg = self.cfg;
        let sys = self.sys;
        let want = |id: &str| opts.only.is_empty() || opts.only.iter().any(|o| o == id);
        let forced = |id: &str| opts.force_download.iter().any(|o| o == id);
        let mut order: Vec<String> = vec![];
        if cfg.hm.is_some() { order.push("home-manager".into()); }
        order.extend(cfg.releases.iter().map(|r| r.id.clone()));
        order.extend(cfg.items.iter().map(|i| i.id.clone()));
        for id in &order {
            if !want(id) {
                if let Some(old) = prev.and_then(|p| p.items.iter().find(|x| &x.id == id)) { done.push(old.clone()); }
                continue;
            }
            let it = {
                let done_ref = &done;
                let mut sink = |cur: &ItemReport| {
                    let mut items = done_ref.clone();
                    items.push(cur.clone());
                    progress(&build_report(cfg, sys, items, cycle, 0, vec![]));
                };
                if id == "home-manager" {
                    let hm = cfg.hm.clone().unwrap();
                    self.eval_hm(&hm, &cfg.host, forced(id), &mut sink)
                } else if let Some(w) = cfg.releases.iter().find(|r| &r.id == id) {
                    self.eval_release(&w.clone())
                } else {
                    let c = cfg.items.iter().find(|i| &i.id == id).unwrap().clone();
                    let mut it = self.eval_image(&c.id, &c.name, "container", &c.image, RunningRef::Container(c.container.clone()), forced(id), &mut sink);
                    let note = it.extra.as_ref().and_then(|e| e.get("running_note").cloned());
                    it.extra = Some(serde_json::json!({"service": c.service, "container": c.container, "running_note": note}));
                    it
                }
            };
            done.push(it);
            std::thread::sleep(Duration::from_millis(40));
        }
        let mut r = build_report(cfg, sys, done, cycle, t0.elapsed().as_millis() as u64, vec![]);
        r.events = diff_events(prev, &r);
        if let Some(hm) = &cfg.hm {
            let dir = hm.profile_link.rsplit_once('/').map(|x| x.0).unwrap_or(".");
            r.generations = generations(&sys.list_links(dir));
        }
        r
    }
}

pub fn build_report(cfg: &Config, sys: &dyn Sys, items: Vec<ItemReport>, cycle: u64, cycle_ms: u64, events: Vec<Event>) -> Report {
    Report { schema: 1, host: cfg.host.clone(), arch: cfg.arch.clone(), daemon_version: env!("CARGO_PKG_VERSION").into(), generated_at: sys.now(),
        poll_interval_s: cfg.poll_interval_s, cycle, items, events,
        generations: vec![],
        config: Some(serde_json::json!({"poll_interval_s": cfg.poll_interval_s, "command_poll_s": cfg.command_poll_s, "predownload": cfg.predownload, "max_download_mb": cfg.max_download_mb, "min_free_gb": cfg.min_free_gb, "install_policy": cfg.install_policy, "items_declared": cfg.items.len()})),
        health: Health { rss_kb: None, uptime_s: 0, cycle_ms, requests: 0, etag_hits: 0, log_tail: vec![] } }
}

/// home-manager-N-link entries -> generations, newest (highest N) last 30 kept.
pub fn generations(links: &[(String, String, u64)]) -> Vec<Generation> {
    let mut g: Vec<Generation> = links.iter().filter_map(|(name, t, m)| Some(Generation { n: parse_generation(name)?, target: t.clone(), mtime: *m })).collect();
    g.sort_by(|a, b| b.n.cmp(&a.n));
    g.truncate(30);
    g
}

/// Running digest of a local image from its RepoDigests, with the reason when there is none.
fn running_from_image(rd: Result<Option<Vec<String>>, String>, img: &ImageRef) -> (Option<String>, String) {
    match rd {
        Ok(Some(list)) => match repo_digest_for(&list, img) {
            Some(d) => (Some(d), String::new()),
            None if list.is_empty() => (None, "running image has no registry digest (built locally or loaded)".to_string()),
            None => (None, format!("running image has no digest for {} (it came from another repository)", img.name())),
        },
        Ok(None) => (None, "running image is not in the local image store".to_string()),
        Err(e) => (None, format!("docker: {}", e)),
    }
}

pub enum RunningRef { Container(String), LocalImage(String) }

/// `/home/u/.local/state/nix/profiles/home-manager-42-link` -> 42
pub fn parse_generation(link: &str) -> Option<u64> {
    let base = link.rsplit('/').next()?;
    let rest = base.strip_prefix("home-manager-")?.strip_suffix("-link")?;
    rest.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::tests::{resp, Fake};
    use std::cell::RefCell;

    const OLD: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
    const NEW: &str = "sha256:2222222222222222222222222222222222222222222222222222222222222222";

    struct FakeSys { free: Option<u64>, files: HashMap<String, String> }
    impl Sys for FakeSys {
        fn now(&self) -> u64 { 1000 }
        fn free_bytes(&self, _: &str) -> Option<u64> { self.free }
        fn read_file(&self, p: &str) -> Option<String> { self.files.get(p).cloned() }
        fn read_link(&self, p: &str) -> Option<String> { self.files.get(p).cloned() }
        fn list_links(&self, _: &str) -> Vec<(String, String, u64)> { vec![] }
    }
    struct FakeDocker { running: Option<String>, local_new: RefCell<bool>, pulls: RefCell<Vec<String>>, pull_ok: bool }
    impl Docker for FakeDocker {
        fn container_image_id(&self, _: &str) -> Result<Option<String>, String> { Ok(Some("sha256:imgid".into())) }
        fn image_repo_digests(&self, r: &str) -> Result<Option<Vec<String>>, String> {
            if r == "sha256:imgid" { return Ok(Some(self.running.iter().map(|d| format!("ghcr.io/o/a@{}", d)).collect())); }
            if r.contains(NEW) { return Ok(if *self.local_new.borrow() { Some(vec![]) } else { None }); }
            if r.contains("latest") { return Ok(Some(self.running.iter().map(|d| format!("ghcr.io/o/a@{}", d)).collect())); }
            Ok(None)
        }
        fn pull(&self, repo: &str, reference: &str, _a: Option<(String, String)>, on_line: &mut dyn FnMut(&str) -> bool) -> Result<(), String> {
            self.pulls.borrow_mut().push(format!("{}@{}", repo, reference));
            on_line(r#"{"status":"Downloading","id":"l","progressDetail":{"current":10,"total":10}}"#);
            if self.pull_ok { *self.local_new.borrow_mut() = true; Ok(()) } else { Err("boom".into()) }
        }
    }
    fn cfg(predl: bool) -> Config {
        serde_json::from_value(serde_json::json!({"schema":1,"host":"h","arch":"aarch64","api_bases":[],"state_dir":"/s","predownload":predl,
            "items":[{"id":"a","name":"a","image":"ghcr.io/o/a:latest","container":"a"}]})).unwrap()
    }
    fn net(latest: &str) -> Fake {
        let idx = format!(r#"{{"manifests":[{{"digest":"{}","platform":{{"os":"linux","architecture":"arm64"}}}}]}}"#, OLD);
        Fake { log: RefCell::new(vec![]), script: vec![
            ("GET".into(), "ghcr.io/token".into(), resp(200, &[], r#"{"token":"T"}"#)),
            ("HEAD".into(), "/manifests/latest".into(), resp(200, &[("docker-content-digest", latest)], "")),
            ("GET".into(), format!("/manifests/{}", NEW), resp(200, &[], &idx)),
            ("GET".into(), format!("/manifests/{}", OLD), resp(200, &[], r#"{"config":{"size":1},"layers":[{"size":1048576}]}"#)),
        ] }
    }
    fn run(cfgv: &Config, running: &str, latest: &str, free: Option<u64>, forced: bool, pull_ok: bool) -> (ItemReport, FakeDocker) {
        let http = net(latest);
        let dk = FakeDocker { running: Some(running.into()), local_new: RefCell::new(false), pulls: RefCell::new(vec![]), pull_ok };
        let sys = FakeSys { free, files: HashMap::new() };
        let mut cache = MemCache::default();
        let it = {
            let mut e = Engine { cfg: cfgv, http: &http, docker: &dk, sys: &sys, cache: &mut cache, rate: RateGuard::default(), creds: HashMap::new() };
            e.eval_image("a", "a", "container", "ghcr.io/o/a:latest", RunningRef::Container("a".into()), forced, &mut |_| {})
        };
        (it, dk)
    }

    #[test]
    fn current_when_running_equals_registry() {
        let (it, dk) = run(&cfg(true), OLD, OLD, Some(50 * GB), false, true);
        assert_eq!(it.state, State::Current);
        assert_eq!(it.verify_ok, Some(true));
        assert!(!it.install_ready);
        assert!(dk.pulls.borrow().is_empty());
        assert_eq!(it.fetch.state, "ok");
    }

    #[test]
    fn behind_without_predownload_reports_ready_to_install_and_never_pulls() {
        let (it, dk) = run(&cfg(false), OLD, NEW, Some(50 * GB), false, true);
        assert_eq!(it.state, State::Behind);
        assert!(it.install_ready);
        assert_eq!(it.verify_ok, Some(false));
        assert!(dk.pulls.borrow().is_empty());
        assert_eq!(it.download.size_bytes, Some(1048577));
        assert_eq!(it.download.state, "none");
    }

    #[test]
    fn predownload_pulls_by_digest_and_becomes_ready() {
        let (it, dk) = run(&cfg(true), OLD, NEW, Some(50 * GB), false, true);
        assert_eq!(dk.pulls.borrow().as_slice(), [format!("ghcr.io/o/a@{}", NEW)]);
        assert_eq!(it.state, State::Ready);
        assert_eq!((it.download.state.as_str(), it.download.percent), ("done", 100));
        assert!(it.install_ready);
    }

    #[test]
    fn progress_snapshots_say_downloading_and_done_counts_all_bytes() {
        let http = net(NEW);
        let dk = FakeDocker { running: Some(OLD.into()), local_new: RefCell::new(false), pulls: RefCell::new(vec![]), pull_ok: true };
        let sys = FakeSys { free: Some(50 * GB), files: HashMap::new() };
        let mut cache = MemCache::default();
        let c = cfg(true);
        let mut seen: Vec<(State, String)> = vec![];
        let it = {
            let mut e = Engine { cfg: &c, http: &http, docker: &dk, sys: &sys, cache: &mut cache, rate: RateGuard::default(), creds: HashMap::new() };
            e.eval_image("a", "a", "container", "ghcr.io/o/a:latest", RunningRef::Container("a".into()), false, &mut |p| seen.push((p.state, p.download.state.clone())))
        };
        assert_eq!(seen.len(), 2, "one snapshot when the pull starts, one for the first progress line");
        assert!(seen.iter().all(|x| *x == (State::Downloading, "running".to_string())));
        assert_eq!((it.download.bytes_done, it.download.bytes_total), (1048577, 1048577));
    }

    #[test]
    fn release_items_are_never_install_ready() {
        let body = r#"[{"tag_name":"p-2","published_at":"2026-02-01T00:00:00Z"}]"#;
        let http = Fake { log: RefCell::new(vec![]), script: vec![("GET".into(), "/releases".into(), resp(200, &[], body))] };
        let dk = FakeDocker { running: None, local_new: RefCell::new(false), pulls: RefCell::new(vec![]), pull_ok: true };
        let sys = FakeSys { free: None, files: HashMap::new() };
        let mut cache = MemCache::default();
        let c = cfg(false);
        let mut e = Engine { cfg: &c, http: &http, docker: &dk, sys: &sys, cache: &mut cache, rate: RateGuard::default(), creds: HashMap::new() };
        let w = ReleaseWatch { id: "r".into(), name: "r".into(), repo: "o/r".into(), tag_prefix: "p-".into(), running_file: None, running_tag: Some("p-1".into()) };
        let it = e.eval_release(&w);
        assert_eq!((it.state, it.install_ready), (State::Behind, false));
    }

    #[test]
    fn failed_pull_stays_behind_with_the_real_cause() {
        let (it, _) = run(&cfg(true), OLD, NEW, Some(50 * GB), false, false);
        assert_eq!(it.state, State::Behind);
        assert_eq!(it.download.state, "failed");
        assert_eq!(it.download.detail.as_deref(), Some("boom"));
    }

    #[test]
    fn disk_gate_blocks_pull_even_when_forced() {
        let (it, dk) = run(&cfg(false), OLD, NEW, Some(12 * GB), true, true);
        assert!(dk.pulls.borrow().is_empty());
        assert_eq!(it.download.state, "skipped");
        assert!(it.download.detail.unwrap().contains("disk headroom"));
        assert_eq!(it.state, State::Behind);
        let (it2, dk2) = run(&cfg(false), OLD, NEW, None, true, true);
        assert!(dk2.pulls.borrow().is_empty());
        assert!(it2.download.detail.unwrap().contains("unknown"));
    }

    #[test]
    fn forced_prefetch_works_when_predownload_off() {
        let (it, dk) = run(&cfg(false), OLD, NEW, Some(50 * GB), true, true);
        assert_eq!(dk.pulls.borrow().len(), 1);
        assert_eq!(it.state, State::Ready);
    }

    #[test]
    fn gate_table() {
        let c = cfg(true);
        assert!(download_gate(&c, false, Some(MB), Some(20 * GB)).is_ok());
        assert!(download_gate(&c, false, Some(301 * MB), Some(500 * GB)).unwrap_err().contains("cap"));
        assert!(download_gate(&c, false, Some(300 * MB), Some(500 * GB)).is_ok());
        assert!(download_gate(&c, false, None, Some(500 * GB)).is_err());
        assert!(download_gate(&c, false, Some(MB), None).is_err());
        assert!(download_gate(&c, false, Some(MB), Some(12 * GB)).is_err());
        assert!(download_gate(&c, false, Some(MB), Some(12 * GB + MB)).is_ok());
        assert!(download_gate(&cfg(false), false, Some(MB), Some(50 * GB)).is_err());
        assert!(download_gate(&cfg(false), true, Some(MB), Some(50 * GB)).is_ok());
    }

    #[test]
    fn throttle_and_deadline_boundaries() {
        let five = Duration::from_secs(5);
        assert!(should_emit(None, five));
        assert!(!should_emit(Some(Duration::from_millis(4999)), five));
        assert!(should_emit(Some(five), five));
        assert!(within_deadline(Duration::from_secs(1799), Duration::from_secs(1800)));
        assert!(!within_deadline(Duration::from_secs(1800), Duration::from_secs(1800)));
    }

    #[test]
    fn gate_uses_binary_units() {
        let c = cfg(true);
        assert!(download_gate(&c, false, Some(300 * 1024 * 1024), Some(100 * 1024 * 1024 * 1024)).is_ok());
        assert!(download_gate(&c, false, Some(300 * 1024 * 1024 + 1), Some(100 * 1024 * 1024 * 1024)).is_err());
        assert!(download_gate(&c, false, Some(1024), Some(12 * 1024 * 1024 * 1024 + 1024)).is_ok());
        assert!(download_gate(&c, false, Some(1024), Some(12 * 1024 * 1024 * 1024 + 1023)).is_err());
    }

    #[test]
    fn absent_container_is_unknown_and_never_pulls() {
        let http = net(NEW);
        let dk = FakeDocker { running: None, local_new: RefCell::new(false), pulls: RefCell::new(vec![]), pull_ok: true };
        let sys = FakeSys { free: Some(50 * GB), files: HashMap::new() };
        let mut cache = MemCache::default();
        let c = cfg(true);
        let mut e = Engine { cfg: &c, http: &http, docker: &dk, sys: &sys, cache: &mut cache, rate: RateGuard::default(), creds: HashMap::new() };
        let it = e.eval_image("a", "a", "container", "ghcr.io/o/a:latest", RunningRef::Container("a".into()), true, &mut |_| {});
        assert_eq!((it.state, it.running.clone()), (State::Unknown, None));
        assert_eq!(it.extra.as_ref().unwrap()["running_note"], "running image has no registry digest (built locally or loaded)");
        assert!(dk.pulls.borrow().is_empty());
        assert_eq!(it.download.size_bytes, None);
        assert_eq!(it.download.state, "none");
        assert_eq!(e.blank("i", "n", "k", None).fetch.state, "none");
        assert_eq!(e.blank("i", "n", "k", None).download.state, "none");
    }

    struct NoEffect(FakeDocker);
    impl Docker for NoEffect {
        fn container_image_id(&self, n: &str) -> Result<Option<String>, String> { self.0.container_image_id(n) }
        fn image_repo_digests(&self, r: &str) -> Result<Option<Vec<String>>, String> { self.0.image_repo_digests(r) }
        fn pull(&self, _: &str, _: &str, _: Option<(String, String)>, _: &mut dyn FnMut(&str) -> bool) -> Result<(), String> { Ok(()) }
    }

    #[test]
    fn pull_that_leaves_no_local_digest_is_a_failed_download() {
        let http = net(NEW);
        let dk = NoEffect(FakeDocker { running: Some(OLD.into()), local_new: RefCell::new(false), pulls: RefCell::new(vec![]), pull_ok: true });
        let sys = FakeSys { free: Some(50 * GB), files: HashMap::new() };
        let mut cache = MemCache::default();
        let c = cfg(true);
        let mut e = Engine { cfg: &c, http: &http, docker: &dk, sys: &sys, cache: &mut cache, rate: RateGuard::default(), creds: HashMap::new() };
        let it = e.eval_image("a", "a", "container", "ghcr.io/o/a:latest", RunningRef::Container("a".into()), false, &mut |_| {});
        assert_eq!((it.state, it.download.state.as_str(), it.download.percent), (State::Behind, "failed", 0));
        assert!(it.download.detail.unwrap().contains("not present locally"));
    }

    #[test]
    fn force_download_is_per_item() {
        let c: Config = serde_json::from_value(serde_json::json!({"schema":1,"host":"h","arch":"aarch64","api_bases":[],"state_dir":"/s","predownload":false,
            "items":[{"id":"a","name":"a","image":"ghcr.io/o/a:latest","container":"a"},{"id":"b","name":"b","image":"ghcr.io/o/a:latest","container":"b"}]})).unwrap();
        let http = net(NEW);
        let dk = FakeDocker { running: Some(OLD.into()), local_new: RefCell::new(false), pulls: RefCell::new(vec![]), pull_ok: true };
        let sys = FakeSys { free: Some(50 * GB), files: HashMap::new() };
        let mut cache = MemCache::default();
        let mut e = Engine { cfg: &c, http: &http, docker: &dk, sys: &sys, cache: &mut cache, rate: RateGuard::default(), creds: HashMap::new() };
        let r = e.run(&Opts { only: vec![], force_download: vec!["b".into()] }, 1, None, &mut |_| {});
        assert_eq!(dk.pulls.borrow().len(), 1);
        let a = r.items.iter().find(|i| i.id == "a").unwrap();
        let b = r.items.iter().find(|i| i.id == "b").unwrap();
        assert_eq!(a.download.state, "none");
        assert_eq!(b.download.state, "done");
    }

    struct Odd { absent: bool }
    impl Docker for Odd {
        fn container_image_id(&self, _: &str) -> Result<Option<String>, String> { if self.absent { Ok(None) } else { Err("socket closed".into()) } }
        fn image_repo_digests(&self, _: &str) -> Result<Option<Vec<String>>, String> { Ok(None) }
        fn pull(&self, _: &str, _: &str, _: Option<(String, String)>, _: &mut dyn FnMut(&str) -> bool) -> Result<(), String> { Ok(()) }
    }

    #[test]
    fn absent_container_and_docker_errors_have_their_own_notes() {
        let c = cfg(false);
        let sys = FakeSys { free: None, files: HashMap::new() };
        for (absent, want) in [(true, "container is not present on this host"), (false, "docker: socket closed")] {
            let http = net(NEW);
            let dk = Odd { absent };
            let mut cache = MemCache::default();
            let mut e = Engine { cfg: &c, http: &http, docker: &dk, sys: &sys, cache: &mut cache, rate: RateGuard::default(), creds: HashMap::new() };
            let it = e.eval_image("a", "a", "container", "ghcr.io/o/a:latest", RunningRef::Container("a".into()), false, &mut |_| {});
            assert_eq!(it.extra.as_ref().unwrap()["running_note"], want);
            assert_eq!(it.state, State::Unknown);
        }
        let http = net(NEW);
        let dk = Odd { absent: true };
        let mut cache = MemCache::default();
        let mut e = Engine { cfg: &c, http: &http, docker: &dk, sys: &sys, cache: &mut cache, rate: RateGuard::default(), creds: HashMap::new() };
        let it = e.eval_image("h", "h", "home-manager", "ghcr.io/o/a:latest", RunningRef::LocalImage("ghcr.io/o/a:latest".into()), false, &mut |_| {});
        assert_eq!(it.extra.as_ref().unwrap()["running_note"], "image is not retained locally");
    }

    #[test]
    fn running_notes_name_the_real_reason() {
        let img = ImageRef::parse("ghcr.io/o/a:latest").unwrap();
        assert_eq!(running_from_image(Ok(Some(vec![format!("ghcr.io/o/a@{}", OLD)])), &img), (Some(OLD.to_string()), String::new()));
        assert!(running_from_image(Ok(Some(vec![])), &img).1.contains("built locally"));
        assert!(running_from_image(Ok(Some(vec![format!("ghcr.io/o/b@{}", OLD)])), &img).1.contains("another repository"));
        assert!(running_from_image(Ok(None), &img).1.contains("not in the local image store"));
        assert_eq!(running_from_image(Err("x".into()), &img).1, "docker: x");
    }

    #[test]
    fn newest_build_already_on_disk_is_ready_without_pulling() {
        let http = net(NEW);
        let dk = FakeDocker { running: Some(OLD.into()), local_new: RefCell::new(true), pulls: RefCell::new(vec![]), pull_ok: true };
        let sys = FakeSys { free: Some(50 * GB), files: HashMap::new() };
        let mut cache = MemCache::default();
        let c = cfg(true);
        let mut e = Engine { cfg: &c, http: &http, docker: &dk, sys: &sys, cache: &mut cache, rate: RateGuard::default(), creds: HashMap::new() };
        let it = e.eval_image("a", "a", "container", "ghcr.io/o/a:latest", RunningRef::Container("a".into()), false, &mut |_| {});
        assert_eq!(it.state, State::Ready);
        assert!(dk.pulls.borrow().is_empty());
        assert_eq!((it.download.state.as_str(), it.download.percent), ("done", 100));
        assert!(it.install_ready);
    }

    #[test]
    fn invalid_image_ref_is_an_error_item() {
        let http = net(NEW);
        let dk = FakeDocker { running: None, local_new: RefCell::new(false), pulls: RefCell::new(vec![]), pull_ok: true };
        let sys = FakeSys { free: None, files: HashMap::new() };
        let mut cache = MemCache::default();
        let c = cfg(false);
        let mut e = Engine { cfg: &c, http: &http, docker: &dk, sys: &sys, cache: &mut cache, rate: RateGuard::default(), creds: HashMap::new() };
        let it = e.eval_image("a", "a", "container", "bad ref", RunningRef::Container("a".into()), false, &mut |_| {});
        assert_eq!((it.state, it.fetch.state.as_str()), (State::Error, "error"));
    }

    #[test]
    fn home_manager_item_reads_local_image_and_generation() {
        let http = net(OLD);
        let dk = FakeDocker { running: Some(OLD.into()), local_new: RefCell::new(false), pulls: RefCell::new(vec![]), pull_ok: true };
        let mut files = HashMap::new();
        files.insert("/p/home-manager".to_string(), "/s/profiles/home-manager-7-link".to_string());
        let sys = FakeSys { free: None, files };
        let mut cache = MemCache::default();
        let c = cfg(false);
        let mut e = Engine { cfg: &c, http: &http, docker: &dk, sys: &sys, cache: &mut cache, rate: RateGuard::default(), creds: HashMap::new() };
        let hm = HmCatalog { image: "ghcr.io/o/a:latest".into(), profile_link: "/p/home-manager".into() };
        let it = e.eval_hm(&hm, "h", false, &mut |_| {});
        assert_eq!((it.kind.as_str(), it.state), ("home-manager", State::Current));
        assert_eq!(it.extra.as_ref().unwrap()["generation"], 7);
        assert_eq!(it.name, "home-manager generation (h)");
        // image not retained locally: running unknown, honest note
        let dk2 = FakeDocker { running: None, local_new: RefCell::new(false), pulls: RefCell::new(vec![]), pull_ok: true };
        let mut cache2 = MemCache::default();
        let mut e2 = Engine { cfg: &c, http: &http, docker: &dk2, sys: &sys, cache: &mut cache2, rate: RateGuard::default(), creds: HashMap::new() };
        let it2 = e2.eval_hm(&hm, "h", false, &mut |_| {});
        assert_eq!(it2.state, State::Unknown);
        assert!(it2.extra.unwrap()["note"].as_str().unwrap().contains("not retained"));
    }

    #[test]
    fn run_orders_items_filters_and_reuses_previous() {
        let c: Config = serde_json::from_value(serde_json::json!({"schema":1,"host":"h","arch":"aarch64","api_bases":[],"state_dir":"/s",
            "items":[{"id":"a","name":"a","image":"ghcr.io/o/a:latest","container":"a","service":"svc-a"},{"id":"b","name":"b","image":"ghcr.io/o/a:latest","container":"b"}],
            "releases":[{"id":"r","name":"r","repo":"o/r","tag_prefix":"p-"}],
            "hm":{"image":"ghcr.io/o/a:latest","profile_link":"/p/home-manager"}})).unwrap();
        let mut http = net(OLD);
        http.script.push(("GET".into(), "/releases".into(), resp(200, &[], r#"[{"tag_name":"p-1","published_at":"2026-01-01T00:00:00Z"}]"#)));
        let dk = FakeDocker { running: Some(OLD.into()), local_new: RefCell::new(false), pulls: RefCell::new(vec![]), pull_ok: true };
        let mut files = HashMap::new();
        files.insert("/p/home-manager".to_string(), "/s/home-manager-2-link".to_string());
        let sys = FakeSys { free: None, files };
        let mut cache = MemCache::default();
        let mut e = Engine { cfg: &c, http: &http, docker: &dk, sys: &sys, cache: &mut cache, rate: RateGuard::default(), creds: HashMap::new() };
        let full = e.run(&Opts::default(), 1, None, &mut |_| {});
        assert_eq!(full.items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), vec!["home-manager", "r", "a", "b"]);
        assert_eq!(full.items[2].extra.as_ref().unwrap()["service"], "svc-a");
        assert_eq!(full.events.len(), 4);
        assert_eq!(full.cycle, 1);
        let n = http.log.borrow().len();
        let part = e.run(&Opts { only: vec!["b".into()], force_download: vec![] }, 2, Some(&full), &mut |_| {});
        assert_eq!(part.items.len(), 4, "items outside `only` are carried over from the previous report");
        assert_eq!(part.items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), vec!["home-manager", "r", "a", "b"]);
        assert_eq!(part.items[2], full.items[2]);
        assert_eq!(part.items[0], full.items[0]);
        assert!(part.events.is_empty());
        assert!(http.log.borrow().len() > n);
        let after = http.log.borrow().len();
        let only_r = e.run(&Opts { only: vec!["r".into()], force_download: vec![] }, 3, None, &mut |_| {});
        assert_eq!(only_r.items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), vec!["r"]);
        assert_eq!(http.log.borrow().len(), after + 1, "only the release was fetched");
    }

    #[test]
    fn pinned_image_that_differs_from_running_is_behind_and_never_pulled() {
        let http = Fake { log: RefCell::new(vec![]), script: vec![] };
        let dk = FakeDocker { running: Some(OLD.into()), local_new: RefCell::new(false), pulls: RefCell::new(vec![]), pull_ok: true };
        let sys = FakeSys { free: Some(50 * GB), files: HashMap::new() };
        let mut cache = MemCache::default();
        let c = cfg(true);
        let mut e = Engine { cfg: &c, http: &http, docker: &dk, sys: &sys, cache: &mut cache, rate: RateGuard::default(), creds: HashMap::new() };
        let it = e.eval_image("a", "a", "container", &format!("ghcr.io/o/a:1@{}", NEW), RunningRef::Container("a".into()), true, &mut |_| {});
        assert_eq!(it.state, State::Behind);
        assert!(dk.pulls.borrow().is_empty());
        assert!(http.log.borrow().is_empty());
        assert_eq!(it.download.size_bytes, None);
    }

    #[test]
    fn release_running_falls_back_to_tag_and_token_file_is_used() {
        let body = r#"[{"tag_name":"p-2","published_at":"2026-02-01T00:00:00Z"}]"#;
        let http = Fake { log: RefCell::new(vec![]), script: vec![("GET".into(), "/releases".into(), resp(200, &[], body))] };
        let dk = FakeDocker { running: None, local_new: RefCell::new(false), pulls: RefCell::new(vec![]), pull_ok: true };
        let mut files = HashMap::new();
        files.insert("/empty".to_string(), "  \n".to_string());
        files.insert("/tok".to_string(), "tkn\n".to_string());
        let sys = FakeSys { free: None, files };
        let mut c = cfg(false);
        let w = ReleaseWatch { id: "r".into(), name: "r".into(), repo: "o/r".into(), tag_prefix: "p-".into(), running_file: Some("/empty".into()), running_tag: Some("p-2".into()) };
        let mut cache = MemCache::default();
        {
            let mut e = Engine { cfg: &c, http: &http, docker: &dk, sys: &sys, cache: &mut cache, rate: RateGuard::default(), creds: HashMap::new() };
            let it = e.eval_release(&w);
            assert_eq!((it.state, it.running.as_deref()), (State::Current, Some("p-2")));
        }
        assert!(!http.log.borrow()[0].2.iter().any(|(k, _)| k == "Authorization"), "blank token file means anonymous");
        c.github_token_file = Some("/tok".into());
        let mut cache2 = MemCache::default();
        let mut e = Engine { cfg: &c, http: &http, docker: &dk, sys: &sys, cache: &mut cache2, rate: RateGuard::default(), creds: HashMap::new() };
        e.eval_release(&w);
        assert!(http.log.borrow()[1].2.iter().any(|(k, v)| k == "Authorization" && v == "Bearer tkn"));
        let bad = ReleaseWatch { tag_prefix: "zzz".into(), ..w.clone() };
        let it = e.eval_release(&bad);
        assert_eq!(it.state, State::Error);
    }

    #[test]
    fn registry_error_is_error_state_not_unknown() {
        let http = Fake { log: RefCell::new(vec![]), script: vec![("GET".into(), "ghcr.io/token".into(), resp(200, &[], r#"{"token":"T"}"#)), ("HEAD".into(), "/manifests/".into(), resp(403, &[], ""))] };
        let dk = FakeDocker { running: Some(OLD.into()), local_new: RefCell::new(false), pulls: RefCell::new(vec![]), pull_ok: true };
        let sys = FakeSys { free: None, files: HashMap::new() };
        let mut cache = MemCache::default();
        let c = cfg(false);
        let mut e = Engine { cfg: &c, http: &http, docker: &dk, sys: &sys, cache: &mut cache, rate: RateGuard::default(), creds: HashMap::new() };
        let it = e.eval_image("a", "a", "container", "ghcr.io/o/a:latest", RunningRef::Container("a".into()), false, &mut |_| {});
        assert_eq!(it.state, State::Error);
        assert_eq!(it.fetch.state, "error");
        assert!(it.fetch.detail.unwrap().contains("denied"));
        assert_eq!(it.verify_ok, None);
        assert!(!it.install_ready);
    }

    #[test]
    fn release_item_and_generation_and_df() {
        let body = r#"[{"tag_name":"p-2","published_at":"2026-02-01T00:00:00Z"},{"tag_name":"p-1","published_at":"2026-01-01T00:00:00Z"}]"#;
        let http = Fake { log: RefCell::new(vec![]), script: vec![("GET".into(), "/releases".into(), resp(200, &[], body))] };
        let dk = FakeDocker { running: None, local_new: RefCell::new(false), pulls: RefCell::new(vec![]), pull_ok: true };
        let mut files = HashMap::new();
        files.insert("/opt/tag".to_string(), "p-1\n".to_string());
        let sys = FakeSys { free: None, files };
        let mut cache = MemCache::default();
        let c = cfg(false);
        let mut e = Engine { cfg: &c, http: &http, docker: &dk, sys: &sys, cache: &mut cache, rate: RateGuard::default(), creds: HashMap::new() };
        let w = ReleaseWatch { id: "r".into(), name: "r".into(), repo: "o/r".into(), tag_prefix: "p-".into(), running_file: Some("/opt/tag".into()), running_tag: None };
        let it = e.eval_release(&w);
        assert_eq!((it.state, it.running.as_deref(), it.latest.as_deref()), (State::Behind, Some("p-1"), Some("p-2")));
        assert_eq!(parse_generation("/h/.local/state/nix/profiles/home-manager-42-link"), Some(42));
        assert_eq!(parse_generation("/x/other-1-link"), None);
        assert_eq!(parse_df("Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/vda 100 50 2048 50% /\n"), Some(2048 * 1024));
        assert_eq!(parse_df("x"), None);
        let g = generations(&[("home-manager-3-link".into(), "/s/a".into(), 5), ("home-manager-10-link".into(), "/s/b".into(), 9), ("home-manager".into(), "/s/c".into(), 1), ("other-4-link".into(), "/s/d".into(), 1)]);
        assert_eq!(g.iter().map(|x| x.n).collect::<Vec<_>>(), vec![10, 3]);
        assert_eq!(g[0].target, "/s/b");
    }

    #[test]
    fn pinned_digest_needs_no_registry_and_is_current() {
        let http = Fake { log: RefCell::new(vec![]), script: vec![] };
        let dk = FakeDocker { running: Some(OLD.into()), local_new: RefCell::new(false), pulls: RefCell::new(vec![]), pull_ok: true };
        let sys = FakeSys { free: None, files: HashMap::new() };
        let mut cache = MemCache::default();
        let c = cfg(false);
        let mut e = Engine { cfg: &c, http: &http, docker: &dk, sys: &sys, cache: &mut cache, rate: RateGuard::default(), creds: HashMap::new() };
        let it = e.eval_image("a", "a", "container", &format!("ghcr.io/o/a:1@{}", OLD), RunningRef::Container("a".into()), false, &mut |_| {});
        assert_eq!(it.state, State::Current);
        assert!(http.log.borrow().is_empty());
    }
}
