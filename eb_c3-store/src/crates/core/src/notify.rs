//! Native notification policy: new builds and install results, deduplicated forever per key and rate limited,
//! with the overflow coalesced into one summary so a fleet-wide rollout is one toast, not fifty.
use crate::model::State;
use crate::tray::HostSummary;
use std::collections::{HashSet, VecDeque};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind { NewBuild, Installed, InstallFailed }

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotifyEvent { pub key: String, pub kind: Kind, pub host: String, pub item: String, pub detail: String }

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice { pub title: String, pub body: String }

/// Events between two snapshots: a new latest digest while the item is behind or ready (new build), behind/ready -> current
/// (installed and verified), anything -> error after being behind or ready (install failed).
pub fn derive_events(prev: &[HostSummary], next: &[HostSummary]) -> Vec<NotifyEvent> {
    let mut out = vec![];
    for h in next {
        let ph = prev.iter().find(|p| p.host == h.host);
        for i in &h.items {
            let before = ph.and_then(|p| p.items.iter().find(|x| x.id == i.id));
            let pending = |s: State| matches!(s, State::Behind | State::Ready | State::Downloading);
            if matches!(i.state, State::Behind | State::Ready) && i.latest.is_some() && before.map(|b| b.latest != i.latest).unwrap_or(true) && ph.is_some() {
                out.push(NotifyEvent { key: format!("new:{}/{}/{}", h.host, i.id, i.latest.clone().unwrap_or_default()), kind: Kind::NewBuild, host: h.host.clone(), item: i.id.clone(), detail: "new build available".into() });
            }
            if let Some(b) = before {
                if pending(b.state) && i.state == State::Current {
                    out.push(NotifyEvent { key: format!("ok:{}/{}/{}", h.host, i.id, i.running.clone().unwrap_or_default()), kind: Kind::Installed, host: h.host.clone(), item: i.id.clone(), detail: "installed and verified".into() });
                }
                if pending(b.state) && i.state == State::Error {
                    out.push(NotifyEvent { key: format!("fail:{}/{}/{}", h.host, i.id, i.error.clone().unwrap_or_default()), kind: Kind::InstallFailed, host: h.host.clone(), item: i.id.clone(), detail: i.error.clone().unwrap_or_else(|| "failed".into()) });
                }
            }
        }
    }
    out
}

pub struct Notifier { seen: HashSet<String>, order: VecDeque<String>, sent: VecDeque<u64>, pub per_window: usize, pub window_s: u64, cap: usize }

impl Notifier {
    pub fn new(per_window: usize, window_s: u64) -> Self {
        Notifier { seen: HashSet::new(), order: VecDeque::new(), sent: VecDeque::new(), per_window, window_s, cap: 2000 }
    }

    fn remember(&mut self, k: &str) -> bool {
        if self.seen.contains(k) { return false; }
        self.seen.insert(k.to_string());
        self.order.push_back(k.to_string());
        if self.order.len() > self.cap { if let Some(o) = self.order.pop_front() { self.seen.remove(&o); } }
        true
    }

    pub fn decide(&mut self, events: &[NotifyEvent], now: u64) -> Vec<Notice> {
        while let Some(&t) = self.sent.front() { if now.saturating_sub(t) >= self.window_s { self.sent.pop_front(); } else { break; } }
        let fresh: Vec<&NotifyEvent> = events.iter().filter(|e| self.remember(&e.key)).collect();
        let room = self.per_window.saturating_sub(self.sent.len());
        let mut out = vec![];
        let (direct, rest) = if fresh.len() > room && room > 0 { (room - 1, fresh.len() - (room - 1)) } else if room == 0 { (0, fresh.len()) } else { (fresh.len(), 0) };
        for e in fresh.iter().take(direct) {
            let title = match e.kind { Kind::NewBuild => "c3-store: new build", Kind::Installed => "c3-store: installed", Kind::InstallFailed => "c3-store: install failed" };
            out.push(Notice { title: title.into(), body: format!("{}/{}: {}", e.host, e.item, e.detail) });
        }
        if rest > 0 && room > 0 { out.push(Notice { title: "c3-store".into(), body: format!("{} more changes across the fleet", rest) }); }
        for _ in 0..out.len() { self.sent.push_back(now); }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tray::ItemBrief;

    fn it(id: &str, s: State, latest: &str) -> ItemBrief {
        ItemBrief { id: id.into(), name: id.into(), state: s, download_state: "none".into(), install_ready: false, running: Some("r1".into()), latest: Some(latest.into()), error: if s == State::Error { Some("boom".into()) } else { None } }
    }
    fn h(items: Vec<ItemBrief>) -> Vec<HostSummary> { vec![HostSummary { host: "oci-apps".into(), stale: false, items }] }
    fn ev(k: &str) -> NotifyEvent { NotifyEvent { key: k.into(), kind: Kind::NewBuild, host: "h".into(), item: k.into(), detail: "d".into() } }

    #[test]
    fn derives_new_build_installed_and_failed() {
        let p = h(vec![it("a", State::Current, "r1"), it("b", State::Behind, "n1"), it("c", State::Behind, "n1"), it("d", State::Ready, "n1")]);
        let n = h(vec![it("a", State::Behind, "n2"), it("b", State::Current, "n1"), it("c", State::Error, "n1"), it("d", State::Ready, "n1")]);
        let e = derive_events(&p, &n);
        let kinds: Vec<_> = e.iter().map(|x| (x.item.as_str(), x.kind.clone())).collect();
        assert_eq!(kinds, vec![("a", Kind::NewBuild), ("b", Kind::Installed), ("c", Kind::InstallFailed)]);
        assert_eq!(e[0].key, "new:oci-apps/a/n2");
        assert_eq!(e[2].detail, "boom");
    }

    #[test]
    fn first_snapshot_never_notifies_about_existing_state() {
        let n = h(vec![it("a", State::Behind, "n2")]);
        assert!(derive_events(&[], &n).is_empty());
        let same = derive_events(&n, &n);
        assert!(same.is_empty());
    }

    #[test]
    fn new_item_on_known_host_counts_as_new_build() {
        let p = h(vec![]);
        let n = h(vec![it("a", State::Behind, "n2")]);
        assert_eq!(derive_events(&p, &n).len(), 1);
        let ok_new = h(vec![it("z", State::Current, "r1")]);
        assert!(derive_events(&p, &ok_new).is_empty());
    }

    #[test]
    fn dedupes_forever_per_key() {
        let mut n = Notifier::new(3, 60);
        assert_eq!(n.decide(&[ev("a")], 100).len(), 1);
        assert_eq!(n.decide(&[ev("a")], 100_000).len(), 0);
        assert_eq!(n.decide(&[ev("a"), ev("b")], 100_000).len(), 1);
    }

    #[test]
    fn rate_limit_coalesces_overflow_into_one_summary() {
        let mut n = Notifier::new(3, 60);
        let evs: Vec<_> = (0..10).map(|i| ev(&format!("k{}", i))).collect();
        let out = n.decide(&evs, 1000);
        assert_eq!(out.len(), 3);
        assert_eq!(out[2].body, "8 more changes across the fleet");
        assert_eq!(out[0].title, "c3-store: new build");
        // window full: new events are swallowed (remembered, not shown)
        assert!(n.decide(&[ev("late")], 1030).is_empty());
        assert!(n.decide(&[ev("late")], 1100).is_empty(), "already remembered");
        let after = n.decide(&[ev("later")], 1061);
        assert_eq!(after.len(), 1);
    }

    #[test]
    fn exactly_the_limit_is_not_coalesced() {
        let mut n = Notifier::new(3, 60);
        let evs: Vec<_> = (0..3).map(|i| ev(&format!("k{}", i))).collect();
        let out = n.decide(&evs, 1000);
        assert_eq!(out.len(), 3);
        assert!(out.iter().all(|o| o.title == "c3-store: new build"));
        let mut one = Notifier::new(1, 60);
        let o = one.decide(&[ev("a"), ev("b")], 5);
        assert_eq!((o.len(), o[0].body.as_str()), (1, "2 more changes across the fleet"));
    }

    #[test]
    fn titles_per_kind_and_memory_cap() {
        let mut n = Notifier::new(10, 60);
        let mut e1 = ev("i"); e1.kind = Kind::Installed;
        let mut e2 = ev("f"); e2.kind = Kind::InstallFailed;
        let out = n.decide(&[e1, e2], 1);
        assert_eq!((out[0].title.as_str(), out[1].title.as_str()), ("c3-store: installed", "c3-store: install failed"));
        let mut fresh = Notifier::new(10, 60);
        fresh.cap = 2;
        fresh.decide(&[ev("c1"), ev("c2")], 500);
        assert!(fresh.decide(&[ev("c1"), ev("c2")], 600).is_empty(), "exactly at the cap nothing is evicted");
        n.cap = 2;
        n.decide(&[ev("x1"), ev("x2"), ev("x3")], 1000);
        assert!(n.seen.len() <= 2);
        assert_eq!(n.decide(&[ev("x1")], 2000).len(), 1, "forgotten keys may notify again");
    }
}
