use serde::{Deserialize, Serialize};
use crate::shared_whisper;
use std::path::{Path, PathBuf};
use std::process::Command;
#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x08000000;

/// Remove whisper special tokens like <|endoftext|>, <|startoftranscript|>, etc.
fn strip_special_tokens(text: &str) -> String {
    let mut result = text.to_string();
    // Remove all <|...|> tokens
    while let Some(start) = result.find("<|") {
        if let Some(end) = result[start..].find("|>") {
            result.replace_range(start..start + end + 2, "");
        } else {
            break;
        }
    }
    result.trim().to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Transcript {
    pub text: String,
    pub language: Option<String>,
    pub duration_ms: u64,
    pub device_used: String,
}

pub struct WhisperEngine {
    binary_path: String,
    fallback_binary_path: Option<String>,
    model_path: String,
    language: String,
    translate: bool,
    /// Initial prompt for whisper; empty means none.
    prompt: String,
    /// Where to look for a shared whisper-server; None disables sharing.
    shared_discovery_file: Option<PathBuf>,
}

impl WhisperEngine {
    pub fn new(binary_path: &str, model_path: &str, language: &str, fallback_binary_path: Option<&str>, translate: bool) -> Self {
        Self {
            binary_path: binary_path.to_string(),
            fallback_binary_path: fallback_binary_path.map(|s| s.to_string()),
            model_path: model_path.to_string(),
            language: language.to_string(),
            translate,
            prompt: String::new(),
            shared_discovery_file: shared_whisper::discovery_file(),
        }
    }

    #[allow(dead_code)]
    pub fn with_prompt(mut self, prompt: &str) -> Self {
        self.prompt = prompt.to_string();
        self
    }

    #[allow(dead_code)]
    pub fn with_discovery_file(mut self, file: Option<PathBuf>) -> Self {
        self.shared_discovery_file = file;
        self
    }

    /// Use a shared whisper-server (e.g. heyclaude's) if one is published for the same model.
    /// Never starts or stops a server. Any error means "use the CLI instead".
    fn try_shared(&self, audio_path: &str) -> Result<(String, u64, u16), String> {
        let file = self.shared_discovery_file.as_ref().ok_or("sharing disabled")?;
        let (port, info) = shared_whisper::find_server_at(
            file,
            &self.model_path,
            shared_whisper::pid_alive,
            shared_whisper::port_accepts,
        )?;
        log::info!(
            "Using shared whisper-server on 127.0.0.1:{} (owner {}, pid {})",
            port,
            info.owner.as_deref().unwrap_or("?"),
            info.pid
        );
        let start = std::time::Instant::now();
        let wav = std::fs::read(audio_path).map_err(|e| format!("read wav: {}", e))?;
        let req = shared_whisper::InferenceRequest {
            language: &self.language,
            prompt: &self.prompt,
            translate: self.translate,
        };
        let raw = shared_whisper::transcribe(port, &wav, &req)?;
        Ok((strip_special_tokens(raw.trim()), start.elapsed().as_millis() as u64, port))
    }

    /// Resolve the whisper binary path.
    /// If user configured a path, use it. Otherwise look for whisper-cli in PATH.
    pub fn resolve_binary(configured_path: &str) -> Result<String, String> {
        if !configured_path.is_empty() && Path::new(configured_path).exists() {
            return Ok(configured_path.to_string());
        }

        // Check common names in PATH
        for name in &["whisper-cli", "whisper-cpp", "main"] {
            let mut cmd = Command::new("where");
            cmd.arg(name);
            #[cfg(target_os = "windows")]
            cmd.creation_flags(CREATE_NO_WINDOW);
            if let Ok(output) = cmd.output() {
                if output.status.success() {
                    let path = String::from_utf8_lossy(&output.stdout)
                        .lines()
                        .next()
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    if !path.is_empty() {
                        return Ok(path);
                    }
                }
            }
        }

        Err("whisper-cli not found. Install whisper.cpp and add to PATH, or set whisper_path in config.".to_string())
    }

    /// Resolve the model file path.
    /// Looks in models_dir for the expected ggml model file.
    pub fn resolve_model(models_dir: &str, model_name: &str) -> Result<String, String> {
        let filename = format!("ggml-{}.bin", model_name);

        // Check configured models dir
        if !models_dir.is_empty() {
            let path = Path::new(models_dir).join(&filename);
            if path.exists() {
                return Ok(path.to_string_lossy().to_string());
            }
        }

        // Check default locations
        let default_dirs = vec![
            dirs::data_dir()
                .unwrap_or_default()
                .join("unmute")
                .join("models"),
            dirs::home_dir()
                .unwrap_or_default()
                .join(".unmute")
                .join("models"),
        ];

        for dir in default_dirs {
            let path = dir.join(&filename);
            if path.exists() {
                return Ok(path.to_string_lossy().to_string());
            }
        }

        Err(format!(
            "Model '{}' not found. Download it and place in models directory.\n\
             Expected file: {}\n\
             Download from: https://huggingface.co/ggerganov/whisper.cpp/tree/main",
            model_name, filename
        ))
    }

    fn run_whisper(&self, binary_path: &str, audio_path: &str) -> Result<(String, u64), String> {
        let start = std::time::Instant::now();

        if !Path::new(binary_path).exists() && binary_path.contains('\\') || binary_path.contains('/') {
            return Err(format!("Whisper binary not found: {}", binary_path));
        }

        let mut cmd = Command::new(binary_path);
        #[cfg(target_os = "windows")]
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd.arg("-m").arg(&self.model_path)
            .arg("-f").arg(audio_path)
            .arg("--no-timestamps")
            .arg("-l").arg(&self.language)
            .arg("--no-prints");

        if self.translate {
            cmd.arg("--translate");
        }
        if !self.prompt.is_empty() {
            cmd.arg("--prompt").arg(&self.prompt);
        }

        let output = cmd.output().map_err(|e| format!("Failed to run whisper: {}", e))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("Whisper failed: {}", stderr));
        }

        let raw_text = String::from_utf8_lossy(&output.stdout).to_string();
        let text = strip_special_tokens(raw_text.trim());
        let duration_ms = start.elapsed().as_millis() as u64;

        Ok((text, duration_ms))
    }

    pub fn transcribe(&self, audio_path: &str, device_label: &str) -> Result<Transcript, String> {
        if !Path::new(&self.model_path).exists() {
            return Err(format!("Whisper model not found: {}", self.model_path));
        }

        log::info!("Transcribing {:?} with model {} ({})", audio_path, self.model_path, device_label);

        // Try a shared, already-loaded whisper-server first; fall back to the CLI on any failure.
        match self.try_shared(audio_path) {
            Ok((text, duration_ms, port)) => {
                log::info!("ASR completed in {}ms (shared server :{}): {:?}", duration_ms, port, text);
                return Ok(Transcript {
                    text,
                    language: Some(self.language.clone()),
                    duration_ms,
                    device_used: "Shared".to_string(),
                });
            }
            Err(e) => log::info!("Shared whisper-server not used: {}", e),
        }

        // Try primary binary
        match self.run_whisper(&self.binary_path, audio_path) {
            Ok((text, duration_ms)) => {
                log::info!("ASR completed in {}ms ({}): {:?}", duration_ms, device_label, text);
                return Ok(Transcript {
                    text,
                    language: Some(self.language.clone()),
                    duration_ms,
                    device_used: device_label.to_string(),
                });
            }
            Err(e) => {
                // If we have a fallback, try it
                if let Some(ref fallback) = self.fallback_binary_path {
                    log::warn!("{} ASR failed ({}), falling back to CPU", device_label, e);
                    match self.run_whisper(fallback, audio_path) {
                        Ok((text, duration_ms)) => {
                            log::info!("ASR completed in {}ms (CPU fallback): {:?}", duration_ms, text);
                            return Ok(Transcript {
                                text,
                                language: Some(self.language.clone()),
                                duration_ms,
                                device_used: "CPU*".to_string(),
                            });
                        }
                        Err(e2) => {
                            return Err(format!("ASR failed on both GPU and CPU.\nGPU: {}\nCPU: {}", e, e2));
                        }
                    }
                }
                return Err(e);
            }
        }
    }
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    struct Fixture {
        dir: PathBuf,
        model: String,
        cli: String,
        discovery: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("unmute-asr-test-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            let model = dir.join("ggml-test.bin");
            std::fs::write(&model, b"not a real model").unwrap();
            let cli = dir.join("fake-whisper-cli.cmd");
            std::fs::write(&cli, "@echo from cli\r\n").unwrap();
            std::fs::write(dir.join("a.wav"), b"RIFF fake wav").unwrap();
            Fixture {
                discovery: dir.join("server.json"),
                model: model.to_string_lossy().to_string(),
                cli: cli.to_string_lossy().to_string(),
                dir,
            }
        }

        fn publish(&self, port: u16, pid: u32, model: &str) {
            let json = serde_json::json!({
                "version": 1, "owner": "test", "port": port, "pid": pid, "model": model
            });
            std::fs::write(&self.discovery, json.to_string()).unwrap();
        }

        fn engine(&self) -> WhisperEngine {
            WhisperEngine::new(&self.cli, &self.model, "auto", None, false)
                .with_prompt("Hello.")
                .with_discovery_file(Some(self.discovery.clone()))
        }

        fn wav(&self) -> String {
            self.dir.join("a.wav").to_string_lossy().to_string()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.dir).ok();
        }
    }

    /// One-shot fake whisper-server. Returns its port and a handle yielding the raw request.
    fn fake_server(body: &'static str) -> (u16, std::thread::JoinHandle<String>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let h = std::thread::spawn(move || {
            // port_accepts() connects once and drops; skip connections that send nothing.
            loop {
                let (mut s, _) = l.accept().unwrap();
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    let n = s.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    req.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&req).to_string();
                    if let Some(i) = text.find("\r\n\r\n") {
                        let len: usize = text
                            .lines()
                            .find_map(|l| l.strip_prefix("Content-Length: "))
                            .and_then(|v| v.trim().parse().ok())
                            .unwrap_or(0);
                        if req.len() >= i + 4 + len {
                            break;
                        }
                    }
                }
                if req.is_empty() {
                    continue;
                }
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                s.write_all(resp.as_bytes()).unwrap();
                return String::from_utf8_lossy(&req).to_string();
            }
        });
        (port, h)
    }

    fn me() -> u32 {
        std::process::id()
    }

    #[test]
    fn uses_shared_server_when_valid() {
        let f = Fixture::new();
        let (port, h) = fake_server(r#"{"text":" from server\n"}"#);
        // Published path uses other case and forward slashes: must still match.
        f.publish(port, me(), &f.model.replace('\\', "/").to_uppercase());
        let t = f.engine().transcribe(&f.wav(), "CPU").unwrap();
        assert_eq!(t.text, "from server");
        assert_eq!(t.device_used, "Shared");
        let req = h.join().unwrap();
        assert!(req.starts_with("POST /inference HTTP/1.1"));
        for field in ["response_format\"\r\n\r\njson", "temperature\"\r\n\r\n0.0", "language\"\r\n\r\nauto", "prompt\"\r\n\r\nHello.", "RIFF fake wav"] {
            assert!(req.contains(field), "request missing {:?}", field);
        }
    }

    #[test]
    fn falls_back_when_server_returns_error() {
        let f = Fixture::new();
        let (port, _h) = fake_server(r#"{"error":"failed to read WAV"}"#);
        f.publish(port, me(), &f.model);
        let t = f.engine().transcribe(&f.wav(), "CPU").unwrap();
        assert_eq!(t.text, "from cli");
        assert_eq!(t.device_used, "CPU");
    }

    #[test]
    fn falls_back_when_port_closed() {
        let f = Fixture::new();
        let port = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        f.publish(port, me(), &f.model);
        assert_eq!(f.engine().transcribe(&f.wav(), "CPU").unwrap().text, "from cli");
    }

    #[test]
    fn falls_back_when_model_differs_or_pid_dead_or_no_file() {
        let f = Fixture::new();
        // No discovery file at all.
        assert_eq!(f.engine().transcribe(&f.wav(), "CPU").unwrap().text, "from cli");

        let (port, _h) = fake_server(r#"{"text":"from server"}"#);
        f.publish(port, me(), r"C:\other\ggml-small.en.bin");
        assert_eq!(f.engine().transcribe(&f.wav(), "CPU").unwrap().text, "from cli");

        // PID 0 is never a live user process.
        f.publish(port, 0, &f.model);
        assert_eq!(f.engine().transcribe(&f.wav(), "CPU").unwrap().text, "from cli");

        // Version mismatch.
        std::fs::write(&f.discovery, format!(
            r#"{{"version":2,"port":{},"pid":{},"model":{:?}}}"#, port, me(), f.model
        )).unwrap();
        assert_eq!(f.engine().transcribe(&f.wav(), "CPU").unwrap().text, "from cli");
    }

    #[test]
    fn sharing_disabled_uses_cli() {
        let f = Fixture::new();
        let t = f.engine().with_discovery_file(None).transcribe(&f.wav(), "CPU").unwrap();
        assert_eq!(t.text, "from cli");
    }
}
