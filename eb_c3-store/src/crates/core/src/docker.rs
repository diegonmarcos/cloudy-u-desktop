//! Docker Engine API over its unix socket (HTTP/1.0, so no chunked framing). No docker CLI needed.
use crate::registry::b64_encode;
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

pub trait Docker {
    /// Image id a container runs; Ok(None) when the container does not exist.
    fn container_image_id(&self, name: &str) -> Result<Option<String>, String>;
    /// RepoDigests of a local image (id or ref); Ok(None) when the image is not present locally.
    fn image_repo_digests(&self, id_or_ref: &str) -> Result<Option<Vec<String>>, String>;
    /// Pull `repo@digest` (or tag) streaming JSON lines to `on_line`; on_line returns false to abort.
    fn pull(&self, repo: &str, reference: &str, auth: Option<(String, String)>, on_line: &mut dyn FnMut(&str) -> bool) -> Result<(), String>;
}

pub struct DockerSock { pub path: String }

pub fn parse_head(head: &str) -> Result<(u16, Vec<(String, String)>), String> {
    let mut l = head.lines();
    let st = l.next().ok_or("empty reply")?;
    let code = st.split_whitespace().nth(1).and_then(|c| c.parse().ok()).ok_or_else(|| format!("bad status line {:?}", st))?;
    Ok((code, l.filter_map(|x| x.split_once(':')).map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string())).collect()))
}

/// `Image` of GET /containers/{name}/json
pub fn container_image(v: &Value) -> Option<String> {
    v.get("Image").and_then(Value::as_str).map(String::from)
}

/// `RepoDigests` of GET /images/{x}/json
pub fn repo_digests(v: &Value) -> Vec<String> {
    v.get("RepoDigests").and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default()
}

/// X-Registry-Auth value: base64 of {"username","password"}.
pub fn registry_auth_header(user: &str, pass: &str) -> String {
    b64_encode(serde_json::json!({"username": user, "password": pass}).to_string().as_bytes())
}

pub fn pct_encode_path(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' | b':' | b'@' => o.push(b as char),
            _ => o.push_str(&format!("%{:02X}", b)),
        }
    }
    o
}

impl DockerSock {
    fn open(&self, method: &str, path: &str, extra: &[(&str, String)]) -> Result<(u16, BufReader<UnixStream>), String> {
        let mut s = UnixStream::connect(&self.path).map_err(|e| format!("docker socket {}: {}", self.path, e))?;
        s.set_read_timeout(Some(Duration::from_secs(120))).ok();
        s.set_write_timeout(Some(Duration::from_secs(10))).ok();
        let mut req = format!("{} {} HTTP/1.0\r\nHost: docker\r\n", method, path);
        for (k, v) in extra { req.push_str(&format!("{}: {}\r\n", k, v)); }
        if method == "POST" { req.push_str("Content-Length: 0\r\n"); }
        req.push_str("\r\n");
        s.write_all(req.as_bytes()).map_err(|e| format!("docker write: {}", e))?;
        let mut r = BufReader::new(s);
        let mut head = String::new();
        loop {
            let mut line = String::new();
            let n = r.read_line(&mut line).map_err(|e| format!("docker read: {}", e))?;
            if n == 0 || line == "\r\n" || line == "\n" { break; }
            head.push_str(&line);
        }
        let (code, _) = parse_head(&head)?;
        Ok((code, r))
    }

    fn get_json(&self, path: &str) -> Result<Option<Value>, String> {
        let (code, mut r) = self.open("GET", path, &[])?;
        let mut body = String::new();
        r.read_to_string(&mut body).map_err(|e| format!("docker read: {}", e))?;
        match code {
            200 => serde_json::from_str(&body).map(Some).map_err(|e| format!("docker json: {}", e)),
            404 => Ok(None),
            c => Err(format!("docker answered {}: {}", c, body.chars().take(120).collect::<String>())),
        }
    }
}

impl Docker for DockerSock {
    fn container_image_id(&self, name: &str) -> Result<Option<String>, String> {
        Ok(self.get_json(&format!("/containers/{}/json", pct_encode_path(name)))?.and_then(|v| container_image(&v)))
    }
    fn image_repo_digests(&self, id_or_ref: &str) -> Result<Option<Vec<String>>, String> {
        Ok(self.get_json(&format!("/images/{}/json", pct_encode_path(id_or_ref)))?.map(|v| repo_digests(&v)))
    }
    fn pull(&self, repo: &str, reference: &str, auth: Option<(String, String)>, on_line: &mut dyn FnMut(&str) -> bool) -> Result<(), String> {
        let mut extra = vec![];
        if let Some((u, p)) = auth { extra.push(("X-Registry-Auth", registry_auth_header(&u, &p))); }
        let path = format!("/images/create?fromImage={}&tag={}", pct_encode_path(repo), pct_encode_path(reference));
        let (code, mut r) = self.open("POST", &path, &extra)?;
        if code != 200 {
            let mut b = String::new();
            let _ = r.read_to_string(&mut b);
            return Err(format!("pull refused {}: {}", code, b.chars().take(160).collect::<String>()));
        }
        let mut line = String::new();
        loop {
            line.clear();
            if r.read_line(&mut line).map_err(|e| format!("pull stream: {}", e))? == 0 { return Ok(()); }
            if !on_line(&line) { return Err("pull aborted".into()); }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn head_and_json_helpers() {
        let (c, h) = parse_head("HTTP/1.0 404 Not Found\r\nContent-Type: application/json\r\n").unwrap();
        assert_eq!(c, 404);
        assert_eq!(h[0], ("content-type".to_string(), "application/json".to_string()));
        assert!(parse_head("").is_err());
        assert!(parse_head("HTTP/1.0 xx").is_err());
        let v: Value = serde_json::from_str(r#"{"Image":"sha256:abc","RepoDigests":["a@sha256:1","b@sha256:2"]}"#).unwrap();
        assert_eq!(container_image(&v).as_deref(), Some("sha256:abc"));
        assert_eq!(repo_digests(&v).len(), 2);
        assert!(repo_digests(&serde_json::json!({})).is_empty());
        assert_eq!(registry_auth_header("u", "p"), b64_encode(br#"{"password":"p","username":"u"}"#));
        assert_eq!(pct_encode_path("ghcr.io/o/a:latest"), "ghcr.io/o/a:latest");
        assert_eq!(pct_encode_path("a b"), "a%20b");
    }
}
