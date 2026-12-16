//! Declared config (rendered by the home-manager module) and the report the daemon sends to the c3 API.
use serde::{Deserialize, Serialize};
use serde_json::Value;

fn d_poll() -> u64 { 600 }
fn d_cmd() -> u64 { 15 }
fn d_sock() -> String { "/var/run/docker.sock".into() }
fn d_cap() -> u64 { 300 }
fn d_free() -> u64 { 12 }
fn d_disk() -> String { "/".into() }
fn d_manual() -> String { "manual".into() }

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Config {
    pub schema: u32,
    pub host: String,
    pub arch: String,
    #[serde(default = "d_poll")]
    pub poll_interval_s: u64,
    #[serde(default = "d_cmd")]
    pub command_poll_s: u64,
    /// mesh-trusted c3 API bases, tried in order (no bearer on the mesh)
    pub api_bases: Vec<String>,
    #[serde(default = "d_sock")]
    pub docker_socket: String,
    #[serde(default)]
    pub docker_config: Option<String>,
    pub state_dir: String,
    #[serde(default)]
    pub predownload: bool,
    #[serde(default = "d_cap")]
    pub max_download_mb: u64,
    #[serde(default = "d_free")]
    pub min_free_gb: u64,
    #[serde(default = "d_disk")]
    pub disk_path: String,
    /// manual (default) | auto-when-gates-pass. Phase 1 only reports the declared policy; the daemon never installs.
    /// The auto path will plug in behind the same gates as CI deploys (disk headroom, consent, provenance, newest-wins lane) and audit.
    #[serde(default = "d_manual")]
    pub install_policy: String,
    #[serde(default)]
    pub github_token_file: Option<String>,
    #[serde(default)]
    pub items: Vec<CatalogItem>,
    #[serde(default)]
    pub hm: Option<HmCatalog>,
    #[serde(default)]
    pub releases: Vec<ReleaseWatch>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CatalogItem {
    pub id: String,
    pub name: String,
    pub image: String,
    pub container: String,
    /// service directory the Ship workflow takes as input (reported so install.request can dispatch it)
    #[serde(default)]
    pub service: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HmCatalog { pub image: String, pub profile_link: String }

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReleaseWatch {
    pub id: String,
    pub name: String,
    pub repo: String,
    pub tag_prefix: String,
    #[serde(default)]
    pub running_file: Option<String>,
    #[serde(default)]
    pub running_tag: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum State { Current, Behind, Downloading, Ready, Unknown, Error }

pub struct ClassifyIn<'a> {
    pub fetch_ok: bool,
    pub running: Option<&'a str>,
    pub latest: Option<&'a str>,
    pub downloading: bool,
    pub local_has_latest: bool,
}

pub fn classify(i: &ClassifyIn) -> State {
    if !i.fetch_ok { return State::Error; }
    let (r, l) = match (i.running, i.latest) { (Some(r), Some(l)) => (r, l), _ => return State::Unknown };
    if r == l { State::Current }
    else if i.downloading { State::Downloading }
    else if i.local_has_latest { State::Ready }
    else { State::Behind }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Stage {
    pub state: String,
    pub at: Option<u64>,
    pub detail: Option<String>,
    #[serde(default)]
    pub etag_hit: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct DownloadStage {
    pub state: String,
    pub percent: u8,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub size_bytes: Option<u64>,
    pub at: Option<u64>,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ItemReport {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub image: Option<String>,
    pub state: State,
    pub running: Option<String>,
    pub latest: Option<String>,
    pub fetch: Stage,
    pub download: DownloadStage,
    /// Install is never done here: the CI-gated deploy path owns it.
    pub install_ready: bool,
    pub install_note: String,
    pub verify_ok: Option<bool>,
    pub extra: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Health {
    pub rss_kb: Option<u64>,
    pub uptime_s: u64,
    pub cycle_ms: u64,
    pub requests: u32,
    pub etag_hits: u32,
    pub log_tail: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Report {
    pub schema: u32,
    pub host: String,
    pub arch: String,
    pub daemon_version: String,
    pub generated_at: u64,
    pub poll_interval_s: u64,
    pub cycle: u64,
    pub items: Vec<ItemReport>,
    pub health: Health,
    #[serde(default)]
    pub events: Vec<Event>,
    #[serde(default)]
    pub generations: Vec<Generation>,
    #[serde(default)]
    pub config: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Generation { pub n: u64, pub target: String, pub mtime: u64 }

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Event { pub ts: u64, pub item: String, pub from: Option<State>, pub to: State, pub detail: String }

/// State transitions between two reports (first report: every item is an event from None).
pub fn diff_events(prev: Option<&Report>, next: &Report) -> Vec<Event> {
    let mut out = vec![];
    for it in &next.items {
        let before = prev.and_then(|p| p.items.iter().find(|x| x.id == it.id)).map(|x| x.state);
        if before != Some(it.state) {
            let detail = format!("{} -> {}", it.running.as_deref().map(short).unwrap_or("?"), it.latest.as_deref().map(short).unwrap_or("?"));
            out.push(Event { ts: next.generated_at, item: it.id.clone(), from: before, to: it.state, detail });
        }
    }
    out
}

pub fn short(d: &str) -> &str {
    let h = d.strip_prefix("sha256:").unwrap_or(d);
    &h[..h.len().min(12)]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(fetch_ok: bool, r: Option<&str>, l: Option<&str>, dl: bool, loc: bool) -> State {
        classify(&ClassifyIn { fetch_ok, running: r, latest: l, downloading: dl, local_has_latest: loc })
    }

    #[test]
    fn classify_table() {
        assert_eq!(c(true, Some("a"), Some("a"), false, false), State::Current);
        assert_eq!(c(true, Some("a"), Some("a"), true, true), State::Current);
        assert_eq!(c(true, Some("a"), Some("b"), false, false), State::Behind);
        assert_eq!(c(true, Some("a"), Some("b"), true, false), State::Downloading);
        assert_eq!(c(true, Some("a"), Some("b"), false, true), State::Ready);
        assert_eq!(c(true, Some("a"), Some("b"), true, true), State::Downloading);
        assert_eq!(c(true, None, Some("b"), false, false), State::Unknown);
        assert_eq!(c(true, Some("a"), None, false, false), State::Unknown);
        assert_eq!(c(false, Some("a"), Some("a"), false, false), State::Error);
    }

    fn rep(ts: u64, items: Vec<(&str, State)>) -> Report {
        Report { schema: 1, host: "h".into(), arch: "x".into(), daemon_version: "0".into(), generated_at: ts, poll_interval_s: 1, cycle: 1, health: Health::default(), events: vec![], generations: vec![], config: None,
            items: items.into_iter().map(|(i, s)| ItemReport { id: i.into(), name: i.into(), kind: "container".into(), image: None, state: s, running: Some("sha256:aaaaaaaaaaaaaaaa".into()), latest: None,
                fetch: Stage::default(), download: DownloadStage::default(), install_ready: false, install_note: String::new(), verify_ok: None, extra: None }).collect() }
    }

    #[test]
    fn events_only_on_change() {
        let a = rep(1, vec![("x", State::Current), ("y", State::Behind)]);
        let first = diff_events(None, &a);
        assert_eq!(first.len(), 2);
        assert_eq!(first[0].from, None);
        let b = rep(2, vec![("x", State::Current), ("y", State::Ready), ("z", State::Unknown)]);
        let ev = diff_events(Some(&a), &b);
        assert_eq!(ev.iter().map(|e| (e.item.as_str(), e.from, e.to)).collect::<Vec<_>>(), vec![("y", Some(State::Behind), State::Ready), ("z", None, State::Unknown)]);
        assert_eq!(ev[0].ts, 2);
        assert!(diff_events(Some(&b), &b).is_empty());
        assert_eq!(short("sha256:0123456789abcdef"), "0123456789ab");
    }

    #[test]
    fn config_defaults() {
        let c: Config = serde_json::from_str(r#"{"schema":1,"host":"h","arch":"aarch64","api_bases":["http://x"],"state_dir":"/s"}"#).unwrap();
        assert_eq!((c.poll_interval_s, c.command_poll_s, c.max_download_mb, c.min_free_gb), (600, 15, 300, 12));
        assert!(!c.predownload && c.items.is_empty() && c.hm.is_none());
        assert_eq!(c.docker_socket, "/var/run/docker.sock");
        assert_eq!(c.disk_path, "/");
        assert_eq!(c.install_policy, "manual");
    }
}
