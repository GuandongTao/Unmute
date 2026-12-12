//! Client for a shared, already-running `whisper-server` (e.g. the one heyclaude publishes).
//!
//! Discovery file: `%LOCALAPPDATA%\whisper-shared\server.json`. Unmute only *uses* a server it
//! finds there; it never starts, stops or kills one. Any failure means "not available" and the
//! caller falls back to the whisper-cli path.

use serde::Deserialize;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_millis(300);
/// The server handles one request at a time, so allow for queueing behind another client.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Deserialize)]
pub struct ServerInfo {
    pub version: u32,
    pub port: u16,
    pub pid: u32,
    pub model: String,
    #[serde(default)]
    pub owner: Option<String>,
}

/// `%LOCALAPPDATA%\whisper-shared\server.json` (or the platform equivalent).
pub fn discovery_file() -> Option<PathBuf> {
    dirs::data_local_dir().map(|d| d.join("whisper-shared").join("server.json"))
}

/// Compare model paths ignoring case and slash direction.
pub fn paths_match(a: &str, b: &str) -> bool {
    let norm = |s: &str| s.trim().replace('\\', "/").to_lowercase();
    norm(a) == norm(b)
}

/// Apply the client rules to a parsed discovery file. Returns the port to use, or why not.
pub fn validate(
    info: &ServerInfo,
    model_path: &str,
    pid_alive: impl Fn(u32) -> bool,
    port_open: impl Fn(u16) -> bool,
) -> Result<u16, String> {
    if info.version != 1 {
        return Err(format!("unsupported version {}", info.version));
    }
    if !paths_match(&info.model, model_path) {
        return Err(format!("model differs ({})", info.model));
    }
    if info.port == 0 {
        return Err("port 0".into());
    }
    if !pid_alive(info.pid) {
        return Err(format!("pid {} not running", info.pid));
    }
    if !port_open(info.port) {
        return Err(format!("127.0.0.1:{} not accepting connections", info.port));
    }
    Ok(info.port)
}

/// Read and validate a discovery file. Returns the port of a usable server.
pub fn find_server_at(
    file: &Path,
    model_path: &str,
    pid_alive: impl Fn(u32) -> bool,
    port_open: impl Fn(u16) -> bool,
) -> Result<(u16, ServerInfo), String> {
    let raw = std::fs::read_to_string(file).map_err(|e| format!("no discovery file: {}", e))?;
    let info: ServerInfo =
        serde_json::from_str(&raw).map_err(|e| format!("bad discovery file: {}", e))?;
    let port = validate(&info, model_path, pid_alive, port_open)?;
    Ok((port, info))
}

pub fn port_accepts(port: u16) -> bool {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT).is_ok()
}

#[cfg(target_os = "windows")]
pub fn pid_alive(pid: u32) -> bool {
    use windows::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    if pid == 0 {
        return false;
    }
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut code = 0u32;
        let ok = GetExitCodeProcess(handle, &mut code).is_ok();
        let _ = CloseHandle(handle);
        ok && code == STILL_ACTIVE.0 as u32
    }
}

#[cfg(not(target_os = "windows"))]
pub fn pid_alive(pid: u32) -> bool {
    pid != 0 && Path::new(&format!("/proc/{}", pid)).exists()
}

pub struct InferenceRequest<'a> {
    pub language: &'a str,
    pub prompt: &'a str,
    pub translate: bool,
}

pub fn build_multipart(boundary: &str, fields: &[(&str, &str)], wav: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(wav.len() + 512);
    for (name, value) in fields {
        body.extend_from_slice(
            format!(
                "--{}\r\nContent-Disposition: form-data; name=\"{}\"\r\n\r\n{}\r\n",
                boundary, name, value
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "--{}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\n\
             Content-Type: audio/wav\r\n\r\n",
            boundary
        )
        .as_bytes(),
    );
    body.extend_from_slice(wav);
    body.extend_from_slice(format!("\r\n--{}--\r\n", boundary).as_bytes());
    body
}

/// POST /inference to 127.0.0.1:<port>. Plain std networking: this runs inside the
/// tokio runtime, where reqwest's blocking client is not allowed.
pub fn transcribe(port: u16, wav: &[u8], req: &InferenceRequest) -> Result<String, String> {
    let boundary = format!("unmute-{}", uuid::Uuid::new_v4().simple());
    let mut fields = vec![
        ("response_format", "json"),
        ("temperature", "0.0"),
        ("language", req.language),
    ];
    if !req.prompt.is_empty() {
        fields.push(("prompt", req.prompt));
    }
    if req.translate {
        fields.push(("translate", "true"));
    }
    let body = build_multipart(&boundary, &fields, wav);

    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream =
        TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT).map_err(|e| format!("connect: {}", e))?;
    stream.set_read_timeout(Some(REQUEST_TIMEOUT)).ok();
    stream.set_write_timeout(Some(REQUEST_TIMEOUT)).ok();

    let head = format!(
        "POST /inference HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\
         Content-Type: multipart/form-data; boundary={}\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        port,
        boundary,
        body.len()
    );
    stream.write_all(head.as_bytes()).map_err(|e| format!("send: {}", e))?;
    stream.write_all(&body).map_err(|e| format!("send: {}", e))?;
    stream.flush().ok();

    let mut resp = Vec::new();
    stream.read_to_end(&mut resp).map_err(|e| format!("read: {}", e))?;
    parse_response(&resp)
}

/// Parse an HTTP/1.1 response and pull `text` out of the JSON body.
pub fn parse_response(resp: &[u8]) -> Result<String, String> {
    let split = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("malformed HTTP response")?;
    let head = String::from_utf8_lossy(&resp[..split]);
    let mut body = resp[split + 4..].to_vec();

    let status_line = head.lines().next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("bad status line: {:?}", status_line))?;

    let chunked = head.lines().any(|l| {
        let l = l.to_ascii_lowercase();
        l.starts_with("transfer-encoding:") && l.contains("chunked")
    });
    if chunked {
        body = dechunk(&body)?;
    }

    if status != 200 {
        return Err(format!(
            "HTTP {}: {}",
            status,
            String::from_utf8_lossy(&body).chars().take(200).collect::<String>()
        ));
    }

    let v: serde_json::Value =
        serde_json::from_slice(&body).map_err(|e| format!("bad JSON reply: {}", e))?;
    if let Some(err) = v.get("error") {
        return Err(format!("server error: {}", err));
    }
    v.get("text")
        .and_then(|t| t.as_str())
        .map(|t| t.to_string())
        .ok_or_else(|| "reply has no text field".to_string())
}

fn dechunk(mut data: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let eol = data
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or("bad chunked body")?;
        let size_str = String::from_utf8_lossy(&data[..eol]);
        let size_str = size_str.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_str, 16).map_err(|_| "bad chunk size")?;
        data = &data[eol + 2..];
        if size == 0 {
            return Ok(out);
        }
        if data.len() < size {
            return Err("truncated chunk".into());
        }
        out.extend_from_slice(&data[..size]);
        data = data.get(size + 2..).unwrap_or(&[]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn info(version: u32, model: &str) -> ServerInfo {
        ServerInfo { version, port: 61871, pid: 1234, model: model.into(), owner: None }
    }

    const MODEL: &str = r"C:\Users\Me\AppData\Local\unmute\models\ggml-large-v3-turbo.bin";

    #[test]
    fn path_match_ignores_case_and_slashes() {
        assert!(paths_match(MODEL, "c:/users/me/appdata/local/UNMUTE/models/ggml-large-v3-turbo.bin"));
        assert!(!paths_match(MODEL, r"C:\Users\Me\AppData\Local\unmute\models\ggml-small.en.bin"));
    }

    #[test]
    fn accepts_when_all_checks_pass() {
        assert_eq!(validate(&info(1, MODEL), MODEL, |_| true, |_| true), Ok(61871));
    }

    #[test]
    fn rejects_wrong_version() {
        assert!(validate(&info(2, MODEL), MODEL, |_| true, |_| true).is_err());
    }

    #[test]
    fn rejects_other_model() {
        let other = r"C:\models\ggml-small.en.bin";
        assert!(validate(&info(1, other), MODEL, |_| true, |_| true).is_err());
    }

    #[test]
    fn rejects_dead_pid() {
        assert!(validate(&info(1, MODEL), MODEL, |_| false, |_| true).is_err());
    }

    #[test]
    fn rejects_closed_port() {
        assert!(validate(&info(1, MODEL), MODEL, |_| true, |_| false).is_err());
    }

    #[test]
    fn rejects_missing_or_garbage_file() {
        let dir = std::env::temp_dir().join(format!("unmute-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("server.json");
        assert!(find_server_at(&file, MODEL, |_| true, |_| true).is_err());
        std::fs::write(&file, "{not json").unwrap();
        assert!(find_server_at(&file, MODEL, |_| true, |_| true).is_err());
        std::fs::write(&file, r#"{"version":1,"port":5}"#).unwrap();
        assert!(find_server_at(&file, MODEL, |_| true, |_| true).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn reads_heyclaude_style_file() {
        let dir = std::env::temp_dir().join(format!("unmute-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("server.json");
        let json = serde_json::json!({
            "version": 1, "owner": "heyclaude", "port": 61871, "pid": 19824,
            "model": MODEL.replace('\\', "/"), "language": "auto", "started": 1796096104u64
        });
        std::fs::write(&file, json.to_string()).unwrap();
        let (port, info) = find_server_at(&file, MODEL, |p| p == 19824, |p| p == 61871).unwrap();
        assert_eq!(port, 61871);
        assert_eq!(info.owner.as_deref(), Some("heyclaude"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn real_checks_on_own_process_and_listener() {
        assert!(pid_alive(std::process::id()));
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        assert!(port_accepts(port));
        drop(l);
        assert!(!port_accepts(port));
    }

    #[test]
    fn multipart_layout() {
        let b = build_multipart("XX", &[("language", "auto")], b"RIFF");
        assert_eq!(
            String::from_utf8(b).unwrap(),
            "--XX\r\nContent-Disposition: form-data; name=\"language\"\r\n\r\nauto\r\n\
             --XX\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\n\
             Content-Type: audio/wav\r\n\r\nRIFF\r\n--XX--\r\n"
        );
    }

    #[test]
    fn parses_replies() {
        let ok = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"text\":\" hello\"}";
        assert_eq!(parse_response(ok).unwrap(), " hello");
        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n6\r\n{\"text\r\n7\r\n\":\"hi\"}\r\n0\r\n\r\n";
        assert_eq!(parse_response(chunked).unwrap(), "hi");
        assert!(parse_response(b"HTTP/1.1 200 OK\r\n\r\n{\"error\":\"boom\"}").is_err());
        assert!(parse_response(b"HTTP/1.1 500 Internal\r\n\r\noops").is_err());
        assert!(parse_response(b"garbage").is_err());
    }
}
