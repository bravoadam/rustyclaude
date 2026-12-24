//! A small HTTP service on this machine's Tailscale address that serves usage.json, so
//! other tools on the tailnet can read every account's usage limits and reset times.
//!
//!   GET http://<tailscale ip>:7890/usage            all accounts
//!   GET http://<tailscale ip>:7890/usage/<account>  one account (its email)
//!   GET http://<tailscale ip>:7890/health           no token needed
//!
//! Requests need `Authorization: Bearer <token>` (or `?token=<token>`), the token being
//! in <app data>/usage-api-token. Only the Tailscale address is bound, never the LAN.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const PORT: u16 = 7890;

pub fn start(data_dir: PathBuf) {
    std::thread::spawn(move || {
        let token = token(&data_dir);
        // Tailscale may come up after the app: keep looking for its address.
        let listener = loop {
            if let Some(ip) = tailscale_ip() {
                match TcpListener::bind((ip.as_str(), PORT)) {
                    Ok(l) => {
                        eprintln!("usage API on http://{ip}:{PORT}/usage");
                        break l;
                    }
                    Err(e) => eprintln!("usage API: can't bind {ip}:{PORT}: {e}"),
                }
            }
            std::thread::sleep(Duration::from_secs(30));
        };
        for stream in listener.incoming().flatten() {
            let (dir, token) = (data_dir.clone(), token.clone());
            std::thread::spawn(move || {
                let _ = handle(stream, &dir, &token);
            });
        }
    });
}

fn tailscale_ip() -> Option<String> {
    let out = std::process::Command::new("ip").args(["-4", "-o", "addr", "show", "tailscale0"]).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.split_whitespace().skip_while(|w| *w != "inet").nth(1).map(|a| a.split('/').next().unwrap_or(a).to_string())
}

fn token(dir: &Path) -> String {
    let path = dir.join("usage-api-token");
    if let Ok(t) = std::fs::read_to_string(&path) {
        if !t.trim().is_empty() {
            return t.trim().to_string();
        }
    }
    let mut bytes = [0u8; 24];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = std::io::Read::read_exact(&mut f, &mut bytes);
    }
    let t: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let _ = std::fs::create_dir_all(dir);
    let _ = std::fs::write(&path, &t);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    t
}

fn handle(mut stream: TcpStream, dir: &Path, token: &str) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or("/"));
    let mut auth = None;
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h)? == 0 || h.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            if k.eq_ignore_ascii_case("authorization") {
                auth = v.trim().strip_prefix("Bearer ").map(|s| s.trim().to_string());
            }
        }
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let query_token = query.split('&').find_map(|kv| kv.strip_prefix("token=")).map(str::to_string);
    let reply = |stream: &mut TcpStream, status: &str, body: &str| {
        write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    };
    if method != "GET" {
        return reply(&mut stream, "405 Method Not Allowed", r#"{"error":"GET only"}"#);
    }
    if path == "/health" {
        return reply(&mut stream, "200 OK", r#"{"ok":true}"#);
    }
    if auth.or(query_token).as_deref() != Some(token) {
        return reply(&mut stream, "401 Unauthorized", r#"{"error":"missing or wrong token"}"#);
    }
    let data: serde_json::Value = std::fs::read_to_string(dir.join("usage.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| serde_json::json!({ "accounts": {} }));
    match path.trim_end_matches('/') {
        "/usage" => reply(&mut stream, "200 OK", &data.to_string()),
        p if p.starts_with("/usage/") => {
            let account = percent_decode(&p["/usage/".len()..]);
            match data["accounts"].get(&account) {
                Some(a) => reply(&mut stream, "200 OK", &a.to_string()),
                None => reply(&mut stream, "404 Not Found", r#"{"error":"no such account"}"#),
            }
        }
        _ => reply(&mut stream, "404 Not Found", r#"{"error":"try /usage"}"#),
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
