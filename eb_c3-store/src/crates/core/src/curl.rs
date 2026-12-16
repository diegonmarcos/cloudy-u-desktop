//! HTTP through the system curl. Every request is rendered as a curl config read from stdin, so URLs,
//! bearer tokens and bodies never appear in the process list (no credentials as CLI args).
use std::io::Write;
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Default)]
pub struct HttpResp {
    pub status: u16,
    /// lower-cased names
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResp {
    pub fn header(&self, name: &str) -> Option<&str> {
        let n = name.to_ascii_lowercase();
        self.headers.iter().find(|(k, _)| *k == n).map(|(_, v)| v.as_str())
    }
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

pub trait Http {
    fn request(&self, method: &str, url: &str, headers: &[(String, String)], body: Option<&[u8]>, timeout_s: u64) -> Result<HttpResp, String>;
}

fn q(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '\\' => o.push_str("\\\\"),
            '"' => o.push_str("\\\""),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// The curl config for one request. Header and URL values must not contain line breaks.
pub fn render_config(method: &str, url: &str, headers: &[(String, String)], body: Option<&[u8]>, timeout_s: u64) -> Result<String, String> {
    if url.contains(['\n', '\r']) || headers.iter().any(|(k, v)| k.contains(['\n', '\r']) || v.contains(['\n', '\r'])) {
        return Err("line break in url or header".into());
    }
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err("only http(s) urls".into());
    }
    let mut c = String::new();
    c.push_str("silent\nshow-error\ninclude\n");
    c.push_str(&format!("max-time = {}\nconnect-timeout = {}\n", timeout_s, timeout_s.min(15)));
    match method {
        "GET" => {}
        "HEAD" => c.push_str("head\n"),
        m => c.push_str(&format!("request = {}\n", q(m))),
    }
    for (k, v) in headers {
        c.push_str(&format!("header = {}\n", q(&format!("{}: {}", k, v))));
    }
    if let Some(b) = body {
        let s = std::str::from_utf8(b).map_err(|_| "body must be utf-8".to_string())?;
        c.push_str(&format!("data-binary = {}\n", q(s)));
    }
    c.push_str(&format!("url = {}\n", q(url)));
    Ok(c)
}

/// Parse `curl -i` output: skips 1xx / proxy blocks, takes the last header block before the body.
pub fn parse_response(raw: &[u8]) -> Result<HttpResp, String> {
    let mut rest = raw;
    loop {
        let (head_end, sep) = match find(rest, b"\r\n\r\n") {
            Some(i) => (i, 4),
            None => match find(rest, b"\n\n") { Some(i) => (i, 2), None => return Err("no header block".into()) },
        };
        let head = String::from_utf8_lossy(&rest[..head_end]).into_owned();
        let body = &rest[head_end + sep..];
        let mut lines = head.lines();
        let status_line = lines.next().ok_or("empty response")?;
        let mut parts = status_line.split_whitespace();
        if !parts.next().map(|p| p.starts_with("HTTP/")).unwrap_or(false) {
            return Err(format!("not an http response: {:?}", status_line.chars().take(40).collect::<String>()));
        }
        let status: u16 = parts.next().and_then(|s| s.parse().ok()).ok_or("bad status")?;
        let interim = (100..200).contains(&status) || (status == 200 && status_line.to_ascii_lowercase().contains("connection established"));
        if interim && body.starts_with(b"HTTP/") {
            rest = body;
            continue;
        }
        let headers = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string())).collect();
        return Ok(HttpResp { status, headers, body: body.to_vec() });
    }
}

fn find(h: &[u8], n: &[u8]) -> Option<usize> {
    h.windows(n.len()).position(|w| w == n)
}

pub struct CurlHttp {
    pub curl: String,
}

impl Default for CurlHttp {
    fn default() -> Self {
        CurlHttp { curl: "curl".into() }
    }
}

impl Http for CurlHttp {
    fn request(&self, method: &str, url: &str, headers: &[(String, String)], body: Option<&[u8]>, timeout_s: u64) -> Result<HttpResp, String> {
        let cfg = render_config(method, url, headers, body, timeout_s)?;
        let mut child = Command::new(&self.curl).arg("-q").arg("-K").arg("-").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("curl spawn: {}", e))?;
        child.stdin.take().ok_or("no stdin")?.write_all(cfg.as_bytes()).map_err(|e| format!("curl stdin: {}", e))?;
        let out = child.wait_with_output().map_err(|e| format!("curl wait: {}", e))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(format!("curl exit {}: {}", out.status.code().unwrap_or(-1), err.lines().next().unwrap_or("").chars().take(200).collect::<String>()));
        }
        parse_response(&out.stdout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_keeps_secrets_out_of_args_and_escapes() {
        let c = render_config("POST", "http://10.0.0.6:8081/x", &[("Authorization".into(), "Bearer t0k".into())], Some(br#"{"a":"b\"c"}"#), 20).unwrap();
        assert!(c.contains("request = \"POST\"\n"));
        assert!(c.contains("header = \"Authorization: Bearer t0k\"\n"));
        assert!(c.contains(r#"data-binary = "{\"a\":\"b\\\"c\"}""#));
        assert!(c.contains("max-time = 20\n") && c.contains("connect-timeout = 15\n"));
        assert!(c.ends_with("url = \"http://10.0.0.6:8081/x\"\n"));
        let h = render_config("HEAD", "https://a/b", &[], None, 5).unwrap();
        assert!(h.contains("head\n") && !h.contains("request ="));
        assert!(render_config("GET", "https://a/b", &[], None, 5).unwrap().contains("connect-timeout = 5\n"));
    }

    #[test]
    fn config_rejects_injection_and_non_http() {
        assert!(render_config("GET", "https://a/b\nurl = \"file:///etc/passwd\"", &[], None, 5).is_err());
        assert!(render_config("GET", "https://a", &[("X".into(), "v\nheader = \"y\"".into())], None, 5).is_err());
        assert!(render_config("GET", "file:///etc/passwd", &[], None, 5).is_err());
    }

    #[test]
    fn parses_headers_body_and_skips_interim() {
        let r = parse_response(b"HTTP/1.1 200 OK\r\nEtag: \"abc\"\r\nDocker-Content-Digest: sha256:1\r\n\r\nhello").unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.header("ETag"), Some("\"abc\""));
        assert_eq!(r.text(), "hello");
        let r2 = parse_response(b"HTTP/1.1 100 Continue\r\n\r\nHTTP/2 304 \r\netag: x\r\n\r\n").unwrap();
        assert_eq!(r2.status, 304);
        assert_eq!(r2.header("etag"), Some("x"));
        let c = parse_response(b"HTTP/1.1 200 Connection established\r\n\r\nHTTP/2 200 \r\netag: z\r\n\r\nbody").unwrap();
        assert_eq!((c.status, c.text().as_str(), c.header("etag")), (200, "body", Some("z")));
        // a plain 200 whose body text happens to start with HTTP/ is not an interim block
        let lit = parse_response(b"HTTP/1.1 200 OK\r\n\r\nHTTP/ is a protocol").unwrap();
        assert_eq!(lit.text(), "HTTP/ is a protocol");
        let cont = parse_response(b"HTTP/1.1 100 Continue\r\n\r\nnot http").unwrap();
        assert_eq!((cont.status, cont.text().as_str()), (100, "not http"));
        assert!(parse_response(b"garbage").is_err());
        assert!(parse_response(b"FTP 200 OK\r\n\r\n").is_err());
        let r3 = parse_response(b"HTTP/1.0 401 Unauthorized\nwww-authenticate: Bearer realm=\"r\"\n\nbody").unwrap();
        assert_eq!((r3.status, r3.text().as_str()), (401, "body"));
    }
}
