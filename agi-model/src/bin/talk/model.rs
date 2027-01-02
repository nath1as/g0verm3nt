use serde_json::{json, Value};
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use std::{env, fs, thread};

pub fn weights() -> Result<PathBuf, String> {
    if let Some(p) = env::var_os("SYNTH_GGUF") {
        return Ok(p.into());
    }
    let base = PathBuf::from(env::var_os("HOME").ok_or("set SYNTH_GGUF")?).join(".ollama/models");
    let manifest = fs::read(base.join("manifests/registry.ollama.ai/library/qwen3/8b"))
        .map_err(|_| "Set SYNTH_GGUF to a local chat GGUF or install qwen3:8b locally")?;
    let m: Value = serde_json::from_slice(&manifest).map_err(|e| e.to_string())?;
    let digest = m["layers"]
        .as_array()
        .and_then(|layers| {
            layers
                .iter()
                .find(|l| l["mediaType"] == "application/vnd.ollama.image.model")
        })
        .and_then(|l| l["digest"].as_str())
        .and_then(|s| s.strip_prefix("sha256:"))
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or("invalid local model manifest")?;
    Ok(base.join(format!("blobs/sha256-{digest}")))
}

pub enum Mode<'a> {
    Chat,
    Features,
    Adapted(&'a Path),
}

pub struct Server {
    child: Child,
    dir: PathBuf,
}
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_file(self.dir.join("local.sock"));
        let _ = fs::remove_dir(&self.dir);
    }
}
impl Server {
    pub fn start(mode: Mode<'_>) -> Result<Self, String> {
        let model = weights()?;
        if !model.is_file() {
            return Err(format!("missing GGUF {}", model.display()));
        }
        let server = env::var_os("SYNTH_SERVER").unwrap_or_else(|| {
            if Path::new("/usr/bin/llama-server").exists() {
                "/usr/bin/llama-server".into()
            } else {
                "llama-server".into()
            }
        });
        let dir = PathBuf::from(format!(
            "/tmp/synth-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(|e| e.to_string())?;

        let mut cmd = Command::new(server);
        for (k, _) in env::vars_os() {
            if k.as_encoded_bytes().starts_with(b"LLAMA_ARG_") {
                cmd.env_remove(k);
            }
        }
        match mode {
            Mode::Chat => {}
            Mode::Features => {
                cmd.args([
                    "--embeddings",
                    "--pooling",
                    "none",
                    "--embd-normalize",
                    "-1",
                ]);
            }
            Mode::Adapted(path) => {
                cmd.arg("--lora").arg(path).arg("--lora-init-without-apply");
            }
        }
        let child = cmd
            .arg("--model")
            .arg(model)
            .arg("--host")
            .arg(dir.join("local.sock"))
            .args([
                "--no-webui",
                "--no-slots",
                "--reasoning",
                "off",
                "-c",
                "8192",
                "-np",
                "1",
                "-t",
                "4",
                "--log-disable",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| {
                let _ = fs::remove_dir(&dir);
                format!("cannot start llama-server, check SYNTH_SERVER ({e})")
            })?;
        let mut result = Self { dir, child };
        let deadline = Instant::now() + Duration::from_secs(120);
        while Instant::now() < deadline {
            if let Some(exit) = result.child.try_wait().map_err(|e| e.to_string())? {
                return Err(format!("local llama-server exited during startup ({exit}), check GGUF and available memory"));
            }
            if result.dir.join("local.sock").exists()
                && result
                    .curl("health", "2")
                    .output()
                    .is_ok_and(|r| r.status.success())
            {
                return Ok(result);
            }
            thread::sleep(Duration::from_millis(250));
        }
        Err("local model did not start in two minutes".into())
    }
    fn curl(&self, path: &str, timeout: &str) -> Command {
        let mut cmd = Command::new("curl");
        cmd.args([
            "-q",
            "--noproxy",
            "*",
            "-fsS",
            "--max-filesize",
            "16777216",
            "--max-time",
            timeout,
            "--unix-socket",
        ])
        .arg(self.dir.join("local.sock"))
        .arg(format!("http://localhost/{path}"));
        cmd
    }

    pub fn reply(&self, messages: &[Value], schema: Value) -> Result<String, String> {
        let payload = json!({"model":"local","messages":messages,"temperature":0.0,"max_tokens":700,
            "chat_template_kwargs":{"enable_thinking":false},
            "response_format":{"type":"json_schema","json_schema":{"name":"dialogue","schema":schema}}});
        let data = self.post("v1/chat/completions", payload)?;
        let choice = &data["choices"][0];
        if choice["finish_reason"] == "length" {
            return Err("reply exceeded the local token budget, ask for a shorter answer".into());
        }
        Ok(choice["message"]["content"]
            .as_str()
            .ok_or("missing local model reply")?
            .to_owned())
    }
    pub fn vocab(&self) -> Result<usize, String> {
        let out = self
            .curl("v1/models", "5")
            .output()
            .map_err(|e| e.to_string())?;
        let data: Value = serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())?;
        data["data"][0]["meta"]["n_vocab"]
            .as_u64()
            .filter(|n| (1..=300_000).contains(n))
            .map(|n| n as usize)
            .ok_or("invalid vocabulary size".into())
    }
    pub fn post(&self, path: &str, payload: Value) -> Result<Value, String> {
        let mut request = self
            .curl(path, "120")
            .args([
                "-H",
                "Content-Type: application/json",
                "--data-binary",
                "@-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        let written = request
            .stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes());
        let out = request.wait_with_output().map_err(|e| e.to_string())?;
        written.map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(format!(
                "local inference failed ({}), try /clear or a shorter message",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())
    }
}
