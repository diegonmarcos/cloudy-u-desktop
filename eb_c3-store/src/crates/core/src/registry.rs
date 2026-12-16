//! FETCH: newest digest per image tag (anonymous or declared token path), manifest sizing, GitHub Releases,
//! all through ETag conditional requests and a small on-disk cache so polls stay cheap.
use crate::curl::{Http, HttpResp};
use crate::image::*;
use serde_json::Value;
use std::collections::HashMap;

pub const ACCEPT: &str = "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json";

#[derive(Debug, Clone, PartialEq)]
pub struct CacheEntry {
    pub etag: Option<String>,
    pub value: String,
    pub at: u64,
}

pub trait Cache {
    fn get(&self, key: &str) -> Option<CacheEntry>;
    fn put(&mut self, key: &str, e: CacheEntry);
}

#[derive(Default)]
pub struct MemCache(pub HashMap<String, CacheEntry>);
impl Cache for MemCache {
    fn get(&self, key: &str) -> Option<CacheEntry> { self.0.get(key).cloned() }
    fn put(&mut self, key: &str, e: CacheEntry) { self.0.insert(key.to_string(), e); }
}

/// One JSON file per key under a directory (key hashed to a safe file name).
pub struct FileCache { pub dir: std::path::PathBuf }
fn fnv(s: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() { h ^= b as u64; h = h.wrapping_mul(0x100000001b3); }
    format!("{:016x}", h)
}
impl Cache for FileCache {
    fn get(&self, key: &str) -> Option<CacheEntry> {
        let t = std::fs::read_to_string(self.dir.join(fnv(key))).ok()?;
        let v: Value = serde_json::from_str(&t).ok()?;
        if v.get("key")?.as_str()? != key { return None; }
        Some(CacheEntry { etag: v.get("etag").and_then(Value::as_str).map(String::from), value: v.get("value")?.as_str()?.to_string(), at: v.get("at")?.as_u64()? })
    }
    fn put(&mut self, key: &str, e: CacheEntry) {
        let _ = std::fs::create_dir_all(&self.dir);
        let v = serde_json::json!({"key": key, "etag": e.etag, "value": e.value, "at": e.at});
        let p = self.dir.join(fnv(key));
        let tmp = p.with_extension("tmp");
        if std::fs::write(&tmp, v.to_string()).is_ok() { let _ = std::fs::rename(&tmp, &p); }
    }
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
pub fn b64_encode(d: &[u8]) -> String {
    let mut o = String::new();
    for c in d.chunks(3) {
        let n = ((c[0] as u32) << 16) + ((*c.get(1).unwrap_or(&0) as u32) << 8) + *c.get(2).unwrap_or(&0) as u32;
        o.push(B64[(n >> 18) as usize & 63] as char);
        o.push(B64[(n >> 12) as usize & 63] as char);
        o.push(if c.len() > 1 { B64[(n >> 6) as usize & 63] as char } else { '=' });
        o.push(if c.len() > 2 { B64[n as usize & 63] as char } else { '=' });
    }
    o
}
pub fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let mut o = Vec::new();
    let mut buf = 0u32;
    let mut bits = 0;
    for ch in s.trim().bytes() {
        if ch == b'=' || ch == b'\n' || ch == b'\r' { continue; }
        let v = B64.iter().position(|&x| x == ch)? as u32;
        buf = (buf << 6) + v;
        bits += 6;
        if bits >= 8 { bits -= 8; o.push((buf >> bits) as u8); buf &= (1 << bits) - 1; }
    }
    Some(o)
}

/// Basic credentials for the token endpoint of one registry, from the docker client config
/// (`auths.<registry>.auth` = base64 user:password). Never logged.
pub fn creds_from_docker_config(cfg_json: &str, registry: &str) -> Option<(String, String)> {
    let v: Value = serde_json::from_str(cfg_json).ok()?;
    let auths = v.get("auths")?;
    let a = auths.get(registry).or_else(|| auths.get(&format!("https://{}", registry)))?;
    let raw = b64_decode(a.get("auth")?.as_str()?)?;
    let s = String::from_utf8(raw).ok()?;
    let (u, p) = s.split_once(':')?;
    Some((u.to_string(), p.to_string()))
}

pub struct Registry<'a> {
    pub http: &'a dyn Http,
    pub creds: HashMap<String, (String, String)>,
    tokens: HashMap<String, String>,
    pub requests: u32,
}

impl<'a> Registry<'a> {
    pub fn new(http: &'a dyn Http, creds: HashMap<String, (String, String)>) -> Self {
        Registry { http, creds, tokens: HashMap::new(), requests: 0 }
    }

    fn call(&mut self, method: &str, url: &str, hdrs: &[(String, String)]) -> Result<HttpResp, String> {
        self.requests += 1;
        self.http.request(method, url, hdrs, None, 30)
    }

    fn token_for(&mut self, img: &ImageRef, www: &str) -> Result<String, String> {
        let ch = parse_www_authenticate(www).ok_or_else(|| "registry gave no bearer challenge".to_string())?;
        let url = token_url(&ch, &img.repo);
        let mut h = vec![];
        if let Some((u, p)) = self.creds.get(&img.registry) {
            h.push(("Authorization".to_string(), format!("Basic {}", b64_encode(format!("{}:{}", u, p).as_bytes()))));
        }
        let r = self.call("GET", &url, &h)?;
        if r.status == 401 || r.status == 403 { return Err(format!("registry token endpoint refused ({}): private image or not published, and no declared token path ({} auths in docker config)", r.status, if h.is_empty() { "no" } else { "with" })); }
        if r.status != 200 { return Err(format!("token endpoint {}", r.status)); }
        let v: Value = serde_json::from_slice(&r.body).map_err(|e| format!("token json: {}", e))?;
        v.get("token").or_else(|| v.get("access_token")).and_then(Value::as_str).map(String::from).ok_or_else(|| "no token in response".to_string())
    }

    fn manifest_call(&mut self, method: &str, img: &ImageRef, reference: &str, etag: Option<&str>) -> Result<HttpResp, String> {
        let url = img.manifest_url(reference);
        let key = format!("{}/{}", img.registry, img.repo);
        for attempt in 0..2 {
            let mut h = vec![("Accept".to_string(), ACCEPT.to_string())];
            if let Some(t) = self.tokens.get(&key) { h.push(("Authorization".into(), format!("Bearer {}", t))); }
            if let Some(e) = etag { h.push(("If-None-Match".into(), e.to_string())); }
            let r = self.call(method, &url, &h)?;
            if r.status == 401 && attempt == 0 {
                let www = r.header("www-authenticate").unwrap_or("").to_string();
                let t = self.token_for(img, &www)?;
                self.tokens.insert(key.clone(), t);
                continue;
            }
            return Ok(r);
        }
        Err("auth loop".into())
    }

    /// The digest the tag points at on the registry right now. Returns (digest, etag_hit).
    pub fn latest_digest(&mut self, img: &ImageRef, cache: &mut dyn Cache, now: u64) -> Result<(String, bool), String> {
        if let Some(d) = &img.digest { return Ok((d.clone(), true)); }
        let key = format!("manifest:{}:{}", img.name(), img.tag_or_latest());
        let cached = cache.get(&key);
        let etag = cached.as_ref().and_then(|c| c.etag.clone());
        let r = self.manifest_call("HEAD", img, img.tag_or_latest(), etag.as_deref())?;
        match r.status {
            304 => cached.map(|c| (c.value, true)).ok_or_else(|| "304 without a cached digest".to_string()),
            200 => {
                let d = r.header("docker-content-digest").and_then(normalize_digest).ok_or_else(|| "registry sent no Docker-Content-Digest".to_string())?;
                cache.put(&key, CacheEntry { etag: r.header("etag").map(String::from), value: d.clone(), at: now });
                Ok((d, false))
            }
            401 | 403 => Err(format!("registry denied {} (private image: no declared token path)", img.name())),
            404 => Err(format!("{}:{} not found on the registry", img.name(), img.tag_or_latest())),
            s => Err(format!("registry answered {}", s)),
        }
    }

    /// Bytes to transfer to pull `digest` for `arch` (index -> platform manifest -> config + layers).
    pub fn pull_size(&mut self, img: &ImageRef, digest: &str, arch: &str) -> Result<u64, String> {
        let r = self.manifest_call("GET", img, digest, None)?;
        if r.status != 200 { return Err(format!("manifest {}", r.status)); }
        let v: Value = serde_json::from_slice(&r.body).map_err(|e| format!("manifest json: {}", e))?;
        if is_index(&v) {
            let pd = pick_platform(&v, arch).ok_or_else(|| format!("no linux/{} manifest in index", arch_to_oci(arch)))?;
            let r2 = self.manifest_call("GET", img, &pd, None)?;
            if r2.status != 200 { return Err(format!("platform manifest {}", r2.status)); }
            let v2: Value = serde_json::from_slice(&r2.body).map_err(|e| format!("manifest json: {}", e))?;
            Ok(manifest_size(&v2))
        } else {
            Ok(manifest_size(&v))
        }
    }
}

/// GitHub anonymous budget: stop calling when the remaining quota is low until the reset time.
#[derive(Debug, Default, Clone)]
pub struct RateGuard { pub remaining: Option<u64>, pub reset: Option<u64> }
impl RateGuard {
    pub fn observe(&mut self, r: &HttpResp) {
        self.remaining = r.header("x-ratelimit-remaining").and_then(|v| v.parse().ok()).or(self.remaining);
        self.reset = r.header("x-ratelimit-reset").and_then(|v| v.parse().ok()).or(self.reset);
    }
    pub fn allow(&self, now: u64) -> bool {
        match (self.remaining, self.reset) {
            (Some(rem), Some(reset)) if rem < 5 => now >= reset,
            _ => true,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Release { pub tag: String, pub published_at: String }

/// Releases from the public `releases.atom` feed (no API quota, no token): (tag, updated) per entry.
pub fn parse_atom(repo: &str, xml: &str) -> Vec<Release> {
    let marker = format!("https://github.com/{}/releases/tag/", repo);
    let mut out = vec![];
    for entry in xml.split("<entry>").skip(1) {
        let entry = entry.split("</entry>").next().unwrap_or("");
        let tag = entry.split(marker.as_str()).nth(1).and_then(|r| r.split('"').next()).map(|t| t.to_string());
        let upd = entry.split("<updated>").nth(1).and_then(|r| r.split("</updated>").next()).map(|t| t.trim().to_string());
        if let (Some(tag), Some(upd)) = (tag, upd) { out.push(Release { tag, published_at: upd }); }
    }
    out
}

/// Newest release with `prefix` from the atom feed, looking at up to 3 pages. Returns (release, etag_hit of the last page read).
pub fn latest_release_atom(http: &dyn Http, repo: &str, prefix: &str, cache: &mut dyn Cache, now: u64) -> Result<(Release, bool), String> {
    let mut hit = false;
    for page in 1..=3u32 {
        let key = format!("atom:{}:{}", repo, page);
        let cached = cache.get(&key);
        let mut h = vec![("User-Agent".to_string(), "c3-stored".to_string())];
        if let Some(e) = cached.as_ref().and_then(|c| c.etag.clone()) { h.push(("If-None-Match".into(), e)); }
        let r = http.request("GET", &format!("https://github.com/{}/releases.atom?page={}", repo, page), &h, None, 30)?;
        let body = match r.status {
            304 => { hit = true; cached.map(|c| c.value).ok_or("304 without cache")? }
            200 => { let b = r.text(); cache.put(&key, CacheEntry { etag: r.header("etag").map(String::from), value: b.clone(), at: now }); b }
            s => return Err(format!("releases feed answered {}", s)),
        };
        let found = parse_atom(repo, &body).into_iter().filter(|x| x.tag.starts_with(prefix)).max_by(|a, b| a.published_at.cmp(&b.published_at));
        if let Some(rel) = found { return Ok((rel, hit)); }
    }
    Err(format!("no release with tag prefix {:?} in the first 3 feed pages", prefix))
}

/// Newest non-draft release whose tag starts with `prefix`. Returns (release, etag_hit).
pub fn latest_release(http: &dyn Http, repo: &str, prefix: &str, cache: &mut dyn Cache, rate: &mut RateGuard, now: u64, token: Option<&str>) -> Result<(Release, bool), String> {
    let key = format!("releases:{}", repo);
    let cached = cache.get(&key);
    let body: String;
    let mut hit = false;
    if !rate.allow(now) && cached.is_none() {
        return latest_release_atom(http, repo, prefix, cache, now);
    } else if !rate.allow(now) {
        body = cached.map(|c| c.value).ok_or_else(|| "github rate budget exhausted and nothing cached".to_string())?;
        hit = true;
    } else {
        let mut h = vec![("Accept".to_string(), "application/vnd.github+json".to_string()), ("X-GitHub-Api-Version".into(), "2022-11-28".into()), ("User-Agent".into(), "c3-stored".into())];
        if let Some(t) = token { h.push(("Authorization".into(), format!("Bearer {}", t))); }
        if let Some(e) = cached.as_ref().and_then(|c| c.etag.clone()) { h.push(("If-None-Match".into(), e)); }
        let r = http.request("GET", &format!("https://api.github.com/repos/{}/releases?per_page=30", repo), &h, None, 30)?;
        rate.observe(&r);
        match r.status {
            304 => { body = cached.map(|c| c.value).ok_or("304 without cache")?; hit = true; }
            200 => { body = r.text(); cache.put(&key, CacheEntry { etag: r.header("etag").map(String::from), value: body.clone(), at: now }); }
            403 | 429 => return latest_release_atom(http, repo, prefix, cache, now),
            s => return Err(format!("github answered {}", s)),
        }
    }
    let v: Value = serde_json::from_str(&body).map_err(|e| format!("releases json: {}", e))?;
    newest_release(&v, prefix).map(|r| (r, hit)).ok_or_else(|| format!("no release with tag prefix {:?}", prefix))
}

pub fn newest_release(v: &Value, prefix: &str) -> Option<Release> {
    v.as_array()?.iter()
        .filter(|r| !r.get("draft").and_then(Value::as_bool).unwrap_or(false))
        .filter_map(|r| Some(Release { tag: r.get("tag_name")?.as_str()?.to_string(), published_at: r.get("published_at").and_then(Value::as_str).unwrap_or("").to_string() }))
        .filter(|r| r.tag.starts_with(prefix))
        .max_by(|a, b| a.published_at.cmp(&b.published_at))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Scripted http: (method, url substring) -> response. Records every request.
    pub struct Fake { pub script: Vec<(String, String, HttpResp)>, pub log: RefCell<Vec<(String, String, Vec<(String, String)>)>> }
    impl Http for Fake {
        fn request(&self, m: &str, u: &str, h: &[(String, String)], _b: Option<&[u8]>, _t: u64) -> Result<HttpResp, String> {
            self.log.borrow_mut().push((m.into(), u.into(), h.to_vec()));
            self.script.iter().find(|(sm, su, _)| sm == m && u.contains(su.as_str())).map(|x| x.2.clone()).ok_or_else(|| format!("unscripted {} {}", m, u))
        }
    }
    pub fn resp(status: u16, headers: &[(&str, &str)], body: &str) -> HttpResp {
        HttpResp { status, headers: headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(), body: body.as_bytes().to_vec() }
    }
    const D: &str = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const D2: &str = "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn ghcr_fake(head: HttpResp) -> Fake {
        Fake { log: RefCell::new(vec![]), script: vec![
            ("GET".into(), "ghcr.io/token".into(), resp(200, &[], r#"{"token":"TKN"}"#)),
            ("HEAD".into(), "/manifests/latest".into(), head),
        ] }
    }

    #[test]
    fn base64_roundtrip_and_docker_config() {
        for s in ["", "a", "ab", "abc", "user:pass/+=x"] { assert_eq!(b64_decode(&b64_encode(s.as_bytes())).unwrap(), s.as_bytes()); }
        assert_eq!(b64_encode(b"user:pw"), "dXNlcjpwdw==");
        assert_eq!(b64_encode(b"Man"), "TWFu");
        assert_eq!(b64_encode(&[0xff, 0xfe, 0xfd]), "//79");
        assert_eq!(b64_encode(&[0xff, 0xfe]), "//4=");
        assert_eq!(b64_decode("//79").unwrap(), vec![0xff, 0xfe, 0xfd]);
        assert_eq!(b64_decode("TWFu\n").unwrap(), b"Man");
        assert_eq!(b64_decode("TW=Fu").unwrap(), b"Man");
        assert_eq!(b64_decode("!!!"), None);
        assert_eq!(b64_decode("TW\nFu").unwrap(), b"Man");
        assert_eq!(b64_decode("TW\rFu").unwrap(), b"Man");
        assert_eq!(b64_decode("TW=Fu").unwrap(), b"Man");
        assert_eq!(b64_decode("dXNlcjpwdw==").unwrap(), b"user:pw");
        let cfg = r#"{"auths":{"ghcr.io":{"auth":"dXNlcjpwdw=="}}}"#;
        assert_eq!(creds_from_docker_config(cfg, "ghcr.io"), Some(("user".into(), "pw".into())));
        assert_eq!(creds_from_docker_config(cfg, "quay.io"), None);
        assert_eq!(creds_from_docker_config("nope", "ghcr.io"), None);
    }

    #[test]
    fn anonymous_flow_gets_token_then_digest_and_caches_etag() {
        // first HEAD answers 401 with a challenge; the retry (with a bearer) is scripted separately
        let http = Fake { log: RefCell::new(vec![]), script: vec![
            ("GET".into(), "ghcr.io/token".into(), resp(200, &[], r#"{"token":"TKN"}"#)),
        ] };
        // custom sequencing: use two fakes via a wrapper is overkill, so emulate with a stateful fake
        struct Seq { inner: Fake, n: RefCell<u32> }
        impl Http for Seq {
            fn request(&self, m: &str, u: &str, h: &[(String, String)], b: Option<&[u8]>, t: u64) -> Result<HttpResp, String> {
                if m == "HEAD" {
                    self.inner.log.borrow_mut().push((m.into(), u.into(), h.to_vec()));
                    let has = h.iter().any(|(k, v)| k == "Authorization" && v == "Bearer TKN");
                    *self.n.borrow_mut() += 1;
                    return Ok(if has { resp(200, &[("docker-content-digest", D), ("etag", "\"e1\"")], "") } else { resp(401, &[("www-authenticate", r#"Bearer realm="https://ghcr.io/token",service="ghcr.io""#)], "") });
                }
                self.inner.request(m, u, h, b, t)
            }
        }
        let s = Seq { inner: http, n: RefCell::new(0) };
        let mut cache = MemCache::default();
        let img = ImageRef::parse("ghcr.io/o/a:latest").unwrap();
        let mut reg = Registry::new(&s, HashMap::new());
        let (d, hit) = reg.latest_digest(&img, &mut cache, 100).unwrap();
        assert_eq!((d.as_str(), hit), (D, false));
        assert_eq!(*s.n.borrow(), 2);
        assert_eq!(cache.get("manifest:ghcr.io/o/a:latest").unwrap().etag.as_deref(), Some("\"e1\""));
        // token request carried no credentials (anonymous)
        assert!(!s.inner.log.borrow().iter().any(|(_, u, h)| u.contains("token") && h.iter().any(|(k, _)| k == "Authorization")));
    }

    #[test]
    fn conditional_304_reuses_cached_digest_and_sends_if_none_match() {
        let http = ghcr_fake(resp(304, &[], ""));
        let mut cache = MemCache::default();
        cache.put("manifest:ghcr.io/o/a:latest", CacheEntry { etag: Some("\"e1\"".into()), value: D.into(), at: 1 });
        let img = ImageRef::parse("ghcr.io/o/a").unwrap();
        let mut reg = Registry::new(&http, HashMap::new());
        reg.tokens.insert("ghcr.io/o/a".into(), "TKN".into());
        assert_eq!(reg.latest_digest(&img, &mut cache, 5).unwrap(), (D.to_string(), true));
        let log = http.log.borrow();
        assert!(log[0].2.iter().any(|(k, v)| k == "If-None-Match" && v == "\"e1\""));
        assert_eq!(reg.requests, 1);
    }

    #[test]
    fn errors_are_specific_and_pinned_needs_no_network() {
        let img = ImageRef::parse("ghcr.io/o/a:latest").unwrap();
        for (st, needle) in [(403u16, "denied"), (404, "not found"), (500, "500")] {
            let http = ghcr_fake(resp(st, &[], ""));
            let mut reg = Registry::new(&http, HashMap::new());
            reg.tokens.insert("ghcr.io/o/a".into(), "T".into());
            let e = reg.latest_digest(&img, &mut MemCache::default(), 1).unwrap_err();
            assert!(e.contains(needle), "{} -> {}", st, e);
        }
        let http = ghcr_fake(resp(200, &[], ""));
        let mut reg = Registry::new(&http, HashMap::new());
        reg.tokens.insert("ghcr.io/o/a".into(), "T".into());
        assert!(reg.latest_digest(&img, &mut MemCache::default(), 1).unwrap_err().contains("Docker-Content-Digest"));
        let pinned = ImageRef::parse(&format!("redis:7@{}", D2)).unwrap();
        let none = Fake { script: vec![], log: RefCell::new(vec![]) };
        assert_eq!(Registry::new(&none, HashMap::new()).latest_digest(&pinned, &mut MemCache::default(), 1).unwrap(), (D2.to_string(), true));
        assert!(none.log.borrow().is_empty());
    }

    #[test]
    fn private_image_token_refusal_is_explained() {
        let http = Fake { log: RefCell::new(vec![]), script: vec![("GET".into(), "ghcr.io/token".into(), resp(403, &[], "denied"))] };
        let mut reg = Registry::new(&http, HashMap::new());
        let e = reg.token_for(&ImageRef::parse("ghcr.io/o/a").unwrap(), r#"Bearer realm="https://ghcr.io/token",service="ghcr.io""#).unwrap_err();
        assert!(e.contains("private image or not published") && e.contains("no auths"), "{}", e);
        let mut creds = HashMap::new();
        creds.insert("ghcr.io".to_string(), ("u".to_string(), "p".to_string()));
        let mut reg2 = Registry::new(&http, creds);
        assert!(reg2.token_for(&ImageRef::parse("ghcr.io/o/a").unwrap(), r#"Bearer realm="https://ghcr.io/token""#).unwrap_err().contains("with auths"));
        assert!(http.log.borrow()[1].2.iter().any(|(k, v)| k == "Authorization" && v.starts_with("Basic ")));
    }

    #[test]
    fn pull_size_walks_index_to_platform_manifest() {
        let idx = format!(r#"{{"manifests":[{{"digest":"{}","platform":{{"os":"linux","architecture":"arm64"}}}}]}}"#, D2);
        let http = Fake { log: RefCell::new(vec![]), script: vec![
            ("GET".into(), format!("/manifests/{}", D), resp(200, &[], &idx)),
            ("GET".into(), format!("/manifests/{}", D2), resp(200, &[], r#"{"config":{"size":10},"layers":[{"size":90}]}"#)),
        ] };
        let img = ImageRef::parse("ghcr.io/o/a:latest").unwrap();
        let mut reg = Registry::new(&http, HashMap::new());
        reg.tokens.insert("ghcr.io/o/a".into(), "T".into());
        assert_eq!(reg.pull_size(&img, D, "aarch64").unwrap(), 100);
        assert!(reg.pull_size(&img, D, "x86_64").is_err());
    }

    #[test]
    fn rate_guard_and_releases() {
        let mut g = RateGuard::default();
        assert!(g.allow(0));
        g.observe(&resp(200, &[("x-ratelimit-remaining", "5"), ("x-ratelimit-reset", "1000")], ""));
        assert!(g.allow(0), "5 remaining is still allowed");
        g.observe(&resp(200, &[("x-ratelimit-remaining", "4")], ""));
        assert!(!g.allow(999));
        assert!(g.allow(1000));
        g.observe(&resp(200, &[("x-ratelimit-remaining", "50")], ""));
        assert!(g.allow(0));
        let body = r#"[{"tag_name":"c3-store-v1","published_at":"2026-01-01T00:00:00Z"},{"tag_name":"c3-store-v2","published_at":"2026-02-01T00:00:00Z"},
                      {"tag_name":"c3-store-v3","published_at":"2026-03-01T00:00:00Z","draft":true},{"tag_name":"other-9","published_at":"2026-09-01T00:00:00Z"}]"#;
        let http = Fake { log: RefCell::new(vec![]), script: vec![("GET".into(), "/releases".into(), resp(200, &[("etag", "W/\"x\"")], body))] };
        let mut cache = MemCache::default();
        let mut rate = RateGuard::default();
        let (r, hit) = latest_release(&http, "o/r", "c3-store-v", &mut cache, &mut rate, 10, None).unwrap();
        assert_eq!((r.tag.as_str(), hit), ("c3-store-v2", false));
        assert!(latest_release(&http, "o/r", "nomatch", &mut cache, &mut rate, 10, None).is_err());
        // rate limited by the API: the public atom feed answers without a token
        let atom = r#"<feed><entry><id>x</id><updated>2026-03-01T00:00:00Z</updated><link rel="alternate" type="text/html" href="https://github.com/o/r/releases/tag/c3-store-v9"/></entry><entry><updated>2026-02-01T00:00:00Z</updated><link href="https://github.com/o/r/releases/tag/other-1"/></entry></feed>"#;
        assert_eq!(parse_atom("o/r", atom), vec![Release { tag: "c3-store-v9".into(), published_at: "2026-03-01T00:00:00Z".into() }, Release { tag: "other-1".into(), published_at: "2026-02-01T00:00:00Z".into() }]);
        let limited = Fake { log: RefCell::new(vec![]), script: vec![("GET".into(), "api.github.com".into(), resp(403, &[], "rate")), ("GET".into(), "releases.atom".into(), resp(200, &[("etag", "W/\"a\"")], atom))] };
        let mut c2 = MemCache::default();
        let (rel, _) = latest_release(&limited, "o/r", "c3-store-v", &mut c2, &mut RateGuard::default(), 5, None).unwrap();
        assert_eq!(rel.tag, "c3-store-v9");
        assert!(latest_release(&limited, "o/r", "zzz", &mut c2, &mut RateGuard::default(), 5, None).is_err());
        let atom304 = Fake { log: RefCell::new(vec![]), script: vec![("GET".into(), "releases.atom".into(), resp(304, &[], ""))] };
        let (rel2, hit2) = latest_release_atom(&atom304, "o/r", "c3-store-v", &mut c2, 6).unwrap();
        assert_eq!((rel2.tag.as_str(), hit2), ("c3-store-v9", true));
        assert!(atom304.log.borrow()[0].2.iter().any(|(k, v)| k == "If-None-Match" && v == "W/\"a\""));
        let mut rate0 = RateGuard { remaining: Some(0), reset: Some(10_000) };
        let (rel3, _) = latest_release(&limited, "o/r", "c3-store-v", &mut MemCache::default(), &mut rate0, 7, None).unwrap();
        assert_eq!(rel3.tag, "c3-store-v9");
        // exhausted budget serves the cache and makes no request
        rate.remaining = Some(0); rate.reset = Some(99999);
        let n = http.log.borrow().len();
        let (r2, hit2) = latest_release(&http, "o/r", "c3-store-v", &mut cache, &mut rate, 20, None).unwrap();
        assert!(hit2 && r2.tag == "c3-store-v2");
        assert_eq!(http.log.borrow().len(), n);
        // conditional
        rate.remaining = None;
        let h304 = Fake { log: RefCell::new(vec![]), script: vec![("GET".into(), "/releases".into(), resp(304, &[], ""))] };
        let (r3, hit3) = latest_release(&h304, "o/r", "c3-store-v", &mut cache, &mut rate, 30, None).unwrap();
        assert!(hit3 && r3.tag == "c3-store-v2");
        assert!(h304.log.borrow()[0].2.iter().any(|(k, v)| k == "If-None-Match" && v == "W/\"x\""));
    }

    #[test]
    fn file_cache_roundtrip() {
        let dir = std::env::temp_dir().join(format!("c3store-fc-{}", std::process::id()));
        let mut c = FileCache { dir: dir.clone() };
        assert_ne!(fnv("a"), fnv("b"));
        assert_eq!(fnv("a"), fnv("a"));
        assert_eq!(fnv("a").len(), 16);
        assert_eq!(fnv(""), "cbf29ce484222325");
        assert_eq!(fnv("a"), "af63dc4c8601ec8c");
        assert!(c.get("k").is_none());
        c.put("k", CacheEntry { etag: Some("e".into()), value: "v".into(), at: 7 });
        assert_eq!(c.get("k").unwrap(), CacheEntry { etag: Some("e".into()), value: "v".into(), at: 7 });
        assert!(c.get("other").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }
}
