//! Image references, digests, registry auth challenges, manifest sizing and docker pull progress.
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageRef {
    pub registry: String,
    pub repo: String,
    pub tag: Option<String>,
    pub digest: Option<String>,
}

impl ImageRef {
    pub fn parse(s: &str) -> Result<ImageRef, String> {
        let s = s.trim();
        if s.is_empty() || s.contains(char::is_whitespace) {
            return Err(format!("bad image ref {:?}", s));
        }
        let (rest, digest) = match s.split_once('@') {
            Some((r, d)) => (r, Some(normalize_digest(d).ok_or_else(|| format!("bad digest in {:?}", s))?)),
            None => (s, None),
        };
        let (head, last) = match rest.rsplit_once('/') { Some((h, l)) => (Some(h), l), None => (None, rest) };
        let (last_name, tag) = match last.rsplit_once(':') { Some((n, t)) => (n, Some(t.to_string())), None => (last, None) };
        let name = match head { Some(h) => format!("{}/{}", h, last_name), None => last_name.to_string() };
        if name.is_empty() || tag.as_deref() == Some("") {
            return Err(format!("bad image ref {:?}", s));
        }
        let (registry, repo) = match name.split_once('/') {
            Some((first, tail)) if first.contains('.') || first.contains(':') || first == "localhost" => (first.to_string(), tail.to_string()),
            _ => ("docker.io".to_string(), name.to_string()),
        };
        let registry = if registry == "index.docker.io" { "docker.io".to_string() } else { registry };
        let repo = if registry == "docker.io" && !repo.contains('/') { format!("library/{}", repo) } else { repo };
        Ok(ImageRef { registry, repo, tag, digest })
    }

    /// Pinned by digest: the declaration itself fixes the build, there is nothing newer to fetch.
    pub fn pinned(&self) -> bool {
        self.digest.is_some()
    }

    pub fn tag_or_latest(&self) -> &str {
        self.tag.as_deref().unwrap_or("latest")
    }

    /// Host that serves the /v2 API (docker.io lives on registry-1.docker.io).
    pub fn api_host(&self) -> String {
        if self.registry == "docker.io" { "registry-1.docker.io".to_string() } else { self.registry.clone() }
    }

    /// registry/repo without tag or digest, the form docker prints in RepoDigests.
    pub fn name(&self) -> String {
        format!("{}/{}", self.registry, self.repo)
    }

    pub fn manifest_url(&self, reference: &str) -> String {
        format!("https://{}/v2/{}/manifests/{}", self.api_host(), self.repo, reference)
    }
}

/// `sha256:` plus 64 hex digits, lower-cased; anything else is None.
pub fn normalize_digest(s: &str) -> Option<String> {
    let t = s.trim().to_ascii_lowercase();
    let hex = t.strip_prefix("sha256:")?;
    if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) { Some(t) } else { None }
}

/// The digest docker recorded for `image` among its RepoDigests (`ghcr.io/x/y@sha256:...`).
pub fn repo_digest_for(repo_digests: &[String], image: &ImageRef) -> Option<String> {
    for rd in repo_digests {
        if let Some((name, dig)) = rd.split_once('@') {
            if let (Ok(r), Some(d)) = (ImageRef::parse(name), normalize_digest(dig)) {
                if r.registry == image.registry && r.repo == image.repo {
                    return Some(d);
                }
            }
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Challenge {
    pub realm: String,
    pub service: Option<String>,
    pub scope: Option<String>,
}

/// Split on commas that are not inside double quotes.
pub fn split_params(s: &str) -> Vec<String> {
    let mut out = vec![];
    let mut cur = String::new();
    let mut quoted = false;
    for c in s.chars() {
        match c {
            '"' => { quoted = !quoted; cur.push(c); }
            ',' if !quoted => { out.push(std::mem::take(&mut cur)); }
            _ => cur.push(c),
        }
    }
    out.push(cur);
    out
}

/// `Bearer realm="https://ghcr.io/token",service="ghcr.io",scope="repository:x/y:pull"`
pub fn parse_www_authenticate(h: &str) -> Option<Challenge> {
    let h = h.trim();
    let rest = h.strip_prefix("Bearer ").or_else(|| h.strip_prefix("bearer "))?;
    let mut ch = Challenge::default();
    for part in split_params(rest) {
        if let Some((k, v)) = part.split_once('=') {
            let v = v.trim().trim_matches('"').to_string();
            match k.trim().to_ascii_lowercase().as_str() {
                "realm" => ch.realm = v,
                "service" => ch.service = Some(v),
                "scope" => ch.scope = Some(v),
                _ => {}
            }
        }
    }
    if ch.realm.is_empty() { None } else { Some(ch) }
}

pub fn url_encode(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b':' | b'/' => o.push(b as char),
            _ => o.push_str(&format!("%{:02X}", b)),
        }
    }
    o
}

pub fn token_url(ch: &Challenge, repo: &str) -> String {
    let scope = ch.scope.clone().unwrap_or_else(|| format!("repository:{}:pull", repo));
    let mut u = format!("{}{}scope={}", ch.realm, if ch.realm.contains('?') { "&" } else { "?" }, url_encode(&scope));
    if let Some(s) = &ch.service {
        u.push_str(&format!("&service={}", url_encode(s)));
    }
    u
}

pub fn arch_to_oci(arch: &str) -> &str {
    match arch {
        "aarch64" | "arm64" => "arm64",
        "x86_64" | "amd64" => "amd64",
        other => other,
    }
}

pub fn is_index(v: &Value) -> bool {
    v.get("manifests").map(|m| m.is_array()).unwrap_or(false)
}

/// Digest of the linux/<arch> manifest inside an OCI index / docker manifest list.
pub fn pick_platform(index: &Value, arch: &str) -> Option<String> {
    let want = arch_to_oci(arch);
    for m in index.get("manifests")?.as_array()? {
        let p = m.get("platform")?;
        if p.get("os").and_then(Value::as_str) == Some("linux") && p.get("architecture").and_then(Value::as_str) == Some(want) {
            return normalize_digest(m.get("digest")?.as_str()?);
        }
    }
    None
}

/// Bytes a pull has to transfer: config blob plus every layer of one image manifest.
pub fn manifest_size(m: &Value) -> u64 {
    let cfg = m.pointer("/config/size").and_then(Value::as_u64).unwrap_or(0);
    let layers: u64 = m.get("layers").and_then(Value::as_array).map(|a| a.iter().filter_map(|l| l.get("size").and_then(Value::as_u64)).sum()).unwrap_or(0);
    cfg + layers
}

/// Aggregates docker's `POST /images/create` JSON lines into one byte counter and an error.
#[derive(Debug, Default, Clone)]
pub struct PullProgress {
    layers: BTreeMap<String, (u64, u64)>,
    pub error: Option<String>,
}

impl PullProgress {
    pub fn feed(&mut self, line: &str) {
        let v: Value = match serde_json::from_str(line.trim()) { Ok(v) => v, Err(_) => return };
        if let Some(e) = v.get("error").and_then(Value::as_str) {
            self.error = Some(e.chars().take(300).collect());
            return;
        }
        let id = match v.get("id").and_then(Value::as_str) { Some(i) => i.to_string(), None => return };
        let status = v.get("status").and_then(Value::as_str).unwrap_or("");
        let cur = v.pointer("/progressDetail/current").and_then(Value::as_u64);
        let tot = v.pointer("/progressDetail/total").and_then(Value::as_u64);
        let e = self.layers.entry(id).or_insert((0, 0));
        if let Some(t) = tot { e.1 = t; }
        if let Some(c) = cur { e.0 = c; }
        if matches!(status, "Download complete" | "Pull complete" | "Already exists" | "Extracting") {
            e.0 = e.1;
        }
    }

    pub fn bytes(&self) -> (u64, u64) {
        self.layers.values().fold((0, 0), |a, l| (a.0 + l.0, a.1 + l.1))
    }

    pub fn percent(&self) -> u8 {
        let (c, t) = self.bytes();
        if t == 0 { 0 } else { ((c.min(t) * 100) / t) as u8 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const D: &str = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const D2: &str = "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[test]
    fn parse_ghcr_and_hub_and_pinned() {
        let r = ImageRef::parse("ghcr.io/diegonmarcos/cloudy-c3-api:latest").unwrap();
        assert_eq!((r.registry.as_str(), r.repo.as_str(), r.tag.as_deref()), ("ghcr.io", "diegonmarcos/cloudy-c3-api", Some("latest")));
        assert!(!r.pinned());
        let h = ImageRef::parse("redis:7-alpine").unwrap();
        assert_eq!((h.registry.as_str(), h.repo.as_str(), h.tag.as_deref()), ("docker.io", "library/redis", Some("7-alpine")));
        assert_eq!(h.api_host(), "registry-1.docker.io");
        let u = ImageRef::parse("gitea/gitea").unwrap();
        assert_eq!(u.repo, "gitea/gitea");
        assert_eq!(u.tag_or_latest(), "latest");
        let p = ImageRef::parse(&format!("caddy:2.11.2-alpine@{}", D)).unwrap();
        assert!(p.pinned());
        assert_eq!(p.tag.as_deref(), Some("2.11.2-alpine"));
        let port = ImageRef::parse("localhost:5000/x/y").unwrap();
        assert_eq!((port.registry.as_str(), port.tag.clone()), ("localhost:5000", None));
        assert_eq!(ImageRef::parse("public.ecr.aws/x/y:1").unwrap().api_host(), "public.ecr.aws");
    }

    #[test]
    fn parse_rejects_garbage() {
        assert!(ImageRef::parse("").is_err());
        assert!(ImageRef::parse("a b").is_err());
        assert!(ImageRef::parse("x@sha256:zz").is_err());
        assert!(ImageRef::parse("x:").is_err());
        // a colon before the last slash is a port, not a tag
        let p = ImageRef::parse("host.io:5000/a/b").unwrap();
        assert_eq!((p.registry.as_str(), p.repo.as_str(), p.tag.clone()), ("host.io:5000", "a/b", None));
        let t = ImageRef::parse("host.io:5000/a/b:v1").unwrap();
        assert_eq!(t.tag.as_deref(), Some("v1"));
        let odd = ImageRef::parse("a.b:/c").unwrap();
        assert_eq!((odd.registry.as_str(), odd.repo.as_str(), odd.tag.clone()), ("a.b:", "c", None));
        assert_eq!(ImageRef::parse("index.docker.io/library/x:1").unwrap().registry, "docker.io");
        assert_eq!(ImageRef::parse("ghcr.io/o/a").unwrap().manifest_url("latest"), "https://ghcr.io/v2/o/a/manifests/latest");
        assert_eq!(ImageRef::parse("ghcr.io/o/a:1").unwrap().name(), "ghcr.io/o/a");
    }

    #[test]
    fn digest_normalisation() {
        assert_eq!(normalize_digest(&format!(" {}\n", D.to_uppercase().replace("SHA256", "sha256"))), Some(D.to_string()));
        assert_eq!(normalize_digest("sha256:abc"), None);
        assert_eq!(normalize_digest("md5:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"), None);
        assert_eq!(normalize_digest("sha256:gggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggg"), None);
    }

    #[test]
    fn repo_digest_matches_only_same_repo() {
        let img = ImageRef::parse("ghcr.io/o/a:latest").unwrap();
        let rds = vec![format!("ghcr.io/o/b@{}", D2), format!("ghcr.io/o/a@{}", D), "junk".to_string()];
        assert_eq!(repo_digest_for(&rds, &img), Some(D.to_string()));
        assert_eq!(repo_digest_for(&rds[..1], &img), None);
        let hub = ImageRef::parse("redis:7").unwrap();
        assert_eq!(repo_digest_for(&[format!("redis@{}", D)], &hub), Some(D.to_string()));
    }

    #[test]
    fn challenge_and_token_url() {
        let c = parse_www_authenticate(r#"Bearer realm="https://ghcr.io/token",service="ghcr.io",scope="repository:o/a:pull""#).unwrap();
        assert_eq!(c.realm, "https://ghcr.io/token");
        assert_eq!(c.service.as_deref(), Some("ghcr.io"));
        assert_eq!(token_url(&c, "o/a"), "https://ghcr.io/token?scope=repository:o/a:pull&service=ghcr.io");
        let c2 = parse_www_authenticate(r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io""#).unwrap();
        assert_eq!(token_url(&c2, "library/redis"), "https://auth.docker.io/token?scope=repository:library/redis:pull&service=registry.docker.io");
        let c3 = parse_www_authenticate(r#"bearer realm="https://r/t", scope="repository:a:pull,push" , extra=1"#).unwrap();
        assert_eq!(c3.scope.as_deref(), Some("repository:a:pull,push"));
        assert_eq!(c3.realm, "https://r/t");
        assert_eq!(token_url(&Challenge { realm: "https://r/t?x=1".into(), service: None, scope: None }, "o/a"), "https://r/t?x=1&scope=repository:o/a:pull");
        assert_eq!(split_params(r#"a="1,2",b=3"#), vec![r#"a="1,2""#.to_string(), "b=3".to_string()]);
        assert!(parse_www_authenticate("Basic realm=\"x\"").is_none());
        assert!(parse_www_authenticate("Bearer service=\"x\"").is_none());
        assert_eq!(url_encode("a b&c"), "a%20b%26c");
    }

    #[test]
    fn platform_pick_skips_attestations() {
        let idx: Value = serde_json::from_str(&format!(r#"{{"manifests":[
          {{"digest":"{b}","platform":{{"os":"unknown","architecture":"unknown"}}}},
          {{"digest":"{a}","platform":{{"os":"linux","architecture":"arm64"}}}},
          {{"digest":"{b}","platform":{{"os":"linux","architecture":"amd64"}}}}]}}"#, a = D, b = D2)).unwrap();
        assert!(is_index(&idx));
        assert_eq!(pick_platform(&idx, "aarch64"), Some(D.to_string()));
        assert_eq!(pick_platform(&idx, "x86_64"), Some(D2.to_string()));
        assert_eq!(pick_platform(&idx, "riscv64"), None);
        assert!(!is_index(&serde_json::json!({"layers": []})));
    }

    #[test]
    fn size_sums_config_and_layers() {
        let m = serde_json::json!({"config":{"size":100},"layers":[{"size":1000},{"size":2000},{"nosize":1}]});
        assert_eq!(manifest_size(&m), 3100);
        assert_eq!(manifest_size(&serde_json::json!({})), 0);
    }

    #[test]
    fn pull_progress_aggregates_and_reports_errors() {
        let mut p = PullProgress::default();
        p.feed(r#"{"status":"Downloading","id":"l1","progressDetail":{"current":50,"total":100}}"#);
        p.feed(r#"{"status":"Downloading","id":"l2","progressDetail":{"current":0,"total":300}}"#);
        assert_eq!(p.bytes(), (50, 400));
        assert_eq!(p.percent(), 12);
        p.feed(r#"{"status":"Pull complete","id":"l2"}"#);
        assert_eq!(p.bytes(), (350, 400));
        let mut z = PullProgress::default();
        z.feed(r#"{"status":"Pull complete","id":"nototal"}"#);
        assert_eq!(z.bytes(), (0, 0));
        p.feed("not json");
        p.feed(r#"{"status":"Pulling from x"}"#);
        assert_eq!(p.bytes(), (350, 400));
        assert!(p.error.is_none());
        p.feed(r#"{"error":"denied","errorDetail":{"message":"denied"}}"#);
        assert_eq!(p.error.as_deref(), Some("denied"));
        assert_eq!(PullProgress::default().percent(), 0);
    }
}
