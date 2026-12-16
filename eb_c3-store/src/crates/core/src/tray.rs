//! Tray state mapping: every host's items -> one icon state, a badge count and a tooltip. Pure, so it is tested without a desktop.
use crate::model::State;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemBrief {
    pub id: String,
    pub name: String,
    pub state: State,
    pub download_state: String,
    pub install_ready: bool,
    pub running: Option<String>,
    pub latest: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostSummary {
    pub host: String,
    pub stale: bool,
    pub items: Vec<ItemBrief>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayKind { UpToDate, Updates, Downloading, InstallPending, Failed, Paused, Offline }

impl TrayKind {
    pub fn icon_name(self) -> &'static str {
        match self {
            TrayKind::UpToDate => "ok", TrayKind::Updates => "updates", TrayKind::Downloading => "downloading",
            TrayKind::InstallPending => "pending", TrayKind::Failed => "failed", TrayKind::Paused => "paused", TrayKind::Offline => "offline",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            TrayKind::UpToDate => "up to date", TrayKind::Updates => "updates available", TrayKind::Downloading => "downloading",
            TrayKind::InstallPending => "install pending (gate)", TrayKind::Failed => "failed", TrayKind::Paused => "checks paused", TrayKind::Offline => "no data (offline)",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayModel { pub kind: TrayKind, pub badge: u32, pub tooltip: String }

fn count(hosts: &[HostSummary], f: impl Fn(&ItemBrief) -> bool) -> u32 {
    hosts.iter().flat_map(|h| h.items.iter()).filter(|i| f(i)).count() as u32
}

/// Priority: paused, offline (nothing reachable and nothing known), failed, downloading, install pending, updates, up to date.
pub fn tray_state(hosts: &[HostSummary], paused: bool, reachable: bool) -> TrayModel {
    let errors = count(hosts, |i| i.state == State::Error);
    let downloading = count(hosts, |i| i.state == State::Downloading);
    let ready = count(hosts, |i| i.state == State::Ready);
    let behind = count(hosts, |i| i.state == State::Behind);
    let (kind, badge) = if paused { (TrayKind::Paused, 0) }
        else if !reachable && hosts.is_empty() { (TrayKind::Offline, 0) }
        else if errors > 0 { (TrayKind::Failed, errors) }
        else if downloading > 0 { (TrayKind::Downloading, downloading) }
        else if ready > 0 { (TrayKind::InstallPending, ready) }
        else if behind > 0 { (TrayKind::Updates, behind) }
        else { (TrayKind::UpToDate, 0) };
    let stale = hosts.iter().filter(|h| h.stale).count();
    let mut tooltip = format!("c3-store: {}", kind.label());
    if badge > 0 { tooltip.push_str(&format!(" ({})", badge)); }
    if stale > 0 { tooltip.push_str(&format!(", {} host(s) not reporting", stale)); }
    TrayModel { kind, badge, tooltip }
}

/// One line per host for the quick-status submenu.
pub fn host_line(h: &HostSummary) -> String {
    let n = |s: State| h.items.iter().filter(|i| i.state == s).count();
    let mut l = format!("{}: {} current", h.host, n(State::Current));
    for (s, w) in [(State::Behind, "behind"), (State::Downloading, "downloading"), (State::Ready, "ready"), (State::Error, "failed")] {
        if n(s) > 0 { l.push_str(&format!(", {} {}", n(s), w)); }
    }
    if h.stale { l.push_str(" (stale)"); }
    l
}

/// Items awaiting install, as (host, item) pairs, ready ones first.
pub fn pending_installs(hosts: &[HostSummary]) -> Vec<(String, ItemBrief)> {
    let mut v: Vec<(String, ItemBrief)> = hosts.iter().flat_map(|h| h.items.iter().filter(|i| i.install_ready).map(move |i| (h.host.clone(), i.clone()))).collect();
    v.sort_by_key(|(_, i)| if i.state == State::Ready { 0 } else { 1 });
    v
}

/// Latest failures, newest hosts first, bounded.
pub fn last_errors(hosts: &[HostSummary], max: usize) -> Vec<String> {
    hosts.iter().flat_map(|h| h.items.iter().filter(|i| i.state == State::Error).map(move |i| format!("{}/{}: {}", h.host, i.id, i.error.clone().unwrap_or_else(|| "failed".into())))).take(max).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn it(id: &str, s: State) -> ItemBrief {
        ItemBrief { id: id.into(), name: id.into(), state: s, download_state: "none".into(), install_ready: matches!(s, State::Behind | State::Ready), running: None, latest: None, error: if s == State::Error { Some("denied".into()) } else { None } }
    }
    fn host(n: &str, items: Vec<ItemBrief>) -> HostSummary { HostSummary { host: n.into(), stale: false, items } }

    #[test]
    fn priority_and_badges() {
        let all_ok = [host("a", vec![it("x", State::Current), it("y", State::Unknown)])];
        assert_eq!(tray_state(&all_ok, false, true), TrayModel { kind: TrayKind::UpToDate, badge: 0, tooltip: "c3-store: up to date".into() });
        let behind = [host("a", vec![it("x", State::Behind), it("y", State::Behind), it("z", State::Current)])];
        let m = tray_state(&behind, false, true);
        assert_eq!((m.kind, m.badge), (TrayKind::Updates, 2));
        assert_eq!(m.tooltip, "c3-store: updates available (2)");
        let ready = [host("a", vec![it("x", State::Behind), it("y", State::Ready)])];
        assert_eq!((tray_state(&ready, false, true).kind, tray_state(&ready, false, true).badge), (TrayKind::InstallPending, 1));
        let dl = [host("a", vec![it("x", State::Downloading), it("y", State::Ready), it("z", State::Downloading)])];
        assert_eq!((tray_state(&dl, false, true).kind, tray_state(&dl, false, true).badge), (TrayKind::Downloading, 2));
        let failed = [host("a", vec![it("x", State::Error), it("y", State::Downloading), it("z", State::Behind)])];
        assert_eq!((tray_state(&failed, false, true).kind, tray_state(&failed, false, true).badge), (TrayKind::Failed, 1));
        assert_eq!((tray_state(&failed, true, true).kind, tray_state(&failed, true, true).badge), (TrayKind::Paused, 0));
    }

    #[test]
    fn offline_only_when_nothing_is_known() {
        assert_eq!(tray_state(&[], false, false).kind, TrayKind::Offline);
        assert_eq!(tray_state(&[], false, true).kind, TrayKind::UpToDate);
        assert_eq!(tray_state(&[host("a", vec![it("x", State::Current)])], false, false).kind, TrayKind::UpToDate);
    }

    #[test]
    fn stale_hosts_are_named_in_the_tooltip() {
        let mut h = host("a", vec![it("x", State::Current)]);
        h.stale = true;
        let m = tray_state(&[h, host("b", vec![])], false, true);
        assert_eq!(m.tooltip, "c3-store: up to date, 1 host(s) not reporting");
    }

    #[test]
    fn icon_names_are_distinct() {
        let all = [TrayKind::UpToDate, TrayKind::Updates, TrayKind::Downloading, TrayKind::InstallPending, TrayKind::Failed, TrayKind::Paused, TrayKind::Offline];
        let names: std::collections::HashSet<_> = all.iter().map(|k| k.icon_name()).collect();
        let labels: std::collections::HashSet<_> = all.iter().map(|k| k.label()).collect();
        assert_eq!((names.len(), labels.len()), (7, 7));
        assert_eq!(TrayKind::Failed.icon_name(), "failed");
        assert_eq!(TrayKind::InstallPending.label(), "install pending (gate)");
    }

    #[test]
    fn menu_pieces() {
        let mut h = host("oci-apps", vec![it("a", State::Current), it("b", State::Behind), it("c", State::Ready), it("d", State::Error), it("e", State::Downloading)]);
        assert_eq!(host_line(&h), "oci-apps: 1 current, 1 behind, 1 downloading, 1 ready, 1 failed");
        h.stale = true;
        assert!(host_line(&h).ends_with(" (stale)"));
        assert_eq!(host_line(&host("solo", vec![it("a", State::Current)])), "solo: 1 current");
        assert_eq!(host_line(&host("empty", vec![])), "empty: 0 current");
        let p = pending_installs(&[h.clone()]);
        assert_eq!(p.iter().map(|(_, i)| i.id.as_str()).collect::<Vec<_>>(), vec!["c", "b"]);
        assert_eq!(p[0].0, "oci-apps");
        assert_eq!(last_errors(&[h.clone()], 5), vec!["oci-apps/d: denied".to_string()]);
        let many = host("h", (0..5).map(|i| it(&format!("e{}", i), State::Error)).collect());
        assert_eq!(last_errors(&[many], 3).len(), 3);
        let mut noerr = it("q", State::Error);
        noerr.error = None;
        assert_eq!(last_errors(&[host("h", vec![noerr])], 3), vec!["h/q: failed".to_string()]);
    }
}
