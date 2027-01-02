use serde_json::{json, Value};
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use std::{env, fs, thread};

pub fn weights() -> Result<PathBuf, String> {
    local_weights("SYNTH_GGUF", "qwen3", "8b")
}

pub fn teacher_weights() -> Result<PathBuf, String> {
    local_weights("SYNTH_TEACHER_GGUF", "deepseek-coder-v2", "16b")
}

fn local_weights(variable: &str, name: &str, tag: &str) -> Result<PathBuf, String> {
    if let Some(p) = env::var_os(variable) {
        return Ok(p.into());
    }
    let base = PathBuf::from(env::var_os("HOME").ok_or("set SYNTH_GGUF")?).join(".ollama/models");
    let manifest = fs::read(
        base.join("manifests/registry.ollama.ai/library")
            .join(name)
            .join(tag),
    )
    .map_err(|_| format!("Set {variable} to a local GGUF or install {name}:{tag} locally"))?;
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
        Self::load(weights()?, mode)
    }

    pub fn teacher() -> Result<Self, String> {
        Self::load(teacher_weights()?, Mode::Chat)
    }

    fn load(model: PathBuf, mode: Mode<'_>) -> Result<Self, String> {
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
        complete(messages, schema, |payload| {
            self.post("v1/chat/completions", payload)
        })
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

// Retry only a single local inference. Replaying a turn here could repeat
// a read or a journal update. Never feed an unfinished draft back as data.
fn complete(
    messages: &[Value],
    schema: Value,
    mut post: impl FnMut(Value) -> Result<Value, String>,
) -> Result<String, String> {
    let request = |messages: &[Value], limit: u32| {
        json!({"model":"local","messages":messages,"temperature":0.0,"max_tokens":limit,
        "chat_template_kwargs":{"enable_thinking":false},
        "response_format":{"type":"json_schema","json_schema":{"name":"dialogue","schema":schema}}})
    };
    let data = post(request(messages, 700))?;
    let data = if data["choices"][0]["finish_reason"] == "length" {
        let system = messages
            .first()
            .filter(|m| m["role"] == "system")
            .and_then(|m| m["content"].as_str())
            .ok_or("missing local instructions")?;
        let mut retry = messages.to_vec();
        retry[0]["content"] = json!(format!("{system}\nBe brief. Use at most 40 words in total. Leave unused strings empty. Preserve exact quotations or skip extraction. Finish the JSON immediately."));
        post(request(&retry, 256))?
    } else {
        data
    };
    let choice = &data["choices"][0];
    match choice["finish_reason"].as_str() {
        Some("stop") => choice["message"]["content"]
            .as_str()
            .map(str::to_owned)
            .ok_or("missing local model reply".into()),
        Some("length") => {
            Err("The local model could not finish this response after a shorter retry.".into())
        }
        _ => Err("The local model stopped without a complete response.".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{parse_reply, schema};

    fn prompt() -> [Value; 2] {
        [
            json!({"role":"system","content":"Choose answer. Give one short sentence about your uncertainty and how to reduce it."}),
            json!({"role":"user","content":"what dont you know about the moon?"}),
        ]
    }

    fn completion(reason: &str, text: &str) -> Value {
        json!({"choices":[{"finish_reason":reason,"message":{"content":text}}]})
    }

    #[test]
    fn only_a_complete_retry_can_supply_a_decision() {
        let input = prompt();
        let mut calls = Vec::new();
        let actions = &["answer"];
        let raw = complete(&input, schema(actions), |payload| {
            calls.push(payload);
            if calls.len() == 1 {
                Ok(completion(
                    "length",
                    r#"{"action":"answer","answer":"discard this"}"#,
                ))
            } else {
                Ok(completion(
                    "stop",
                    r#"{"action":"answer","answer":"finished"}"#,
                ))
            }
        })
        .unwrap();
        assert_eq!(parse_reply(&raw, actions).unwrap().answer, "finished");
        assert_eq!(calls.len(), 2);
        assert!(calls[1]["max_tokens"].as_u64() < calls[0]["max_tokens"].as_u64());
        assert_eq!(calls[1]["response_format"], calls[0]["response_format"]);
        assert_eq!(calls[1]["messages"][1], input[1]);
        assert_ne!(calls[1]["messages"][0], input[0]);
        assert!(!calls[1].to_string().contains("discard this"));
    }

    #[test]
    fn repeated_cutoff_and_other_failures_never_publish_the_draft() {
        for (reason, expected) in [("length", 2), ("error", 1)] {
            let mut n = 0;
            let result = complete(&prompt(), schema(&["define", "skip"]), |_| {
                n += 1;
                Ok(completion(reason, "unfinished definition"))
            });
            assert_eq!(n, expected);
            assert!(!result.unwrap_err().contains("unfinished definition"));
        }
    }

    #[test]
    fn answer_and_extraction_fields_stay_separate() {
        let actions = &["answer"];
        let schema = schema(actions);
        assert_eq!(schema["properties"].as_object().unwrap().len(), 2);
        for bad in [
            r#"{"action":"answer"}"#,
            r#"{"action":"web","answer":"text"}"#,
            r#"{"action":"answer","answer":"text","ground":"extra"}"#,
        ] {
            assert!(parse_reply(bad, actions).is_err());
        }
        let definition =
            r#"{"action":"define","lesson":"a lamp","ground":"Vela means a lamp","query":"Vela"}"#;
        assert!(parse_reply(definition, actions).is_err());
        assert_eq!(
            parse_reply(definition, &["define", "skip"]).unwrap().lesson,
            "a lamp"
        );
    }

    #[test]
    #[ignore = "requires local Qwen3 8B GGUF and llama-server"]
    fn live_recovery_after_a_forced_one_token_cutoff() {
        let server = Server::start(Mode::Chat).unwrap();
        let actions = &["answer"];
        let mut n = 0;
        let raw = complete(&prompt(), schema(actions), |mut payload| {
            n += 1;
            if n == 1 {
                payload["max_tokens"] = json!(1);
            }
            server.post("v1/chat/completions", payload)
        })
        .unwrap();
        assert_eq!(n, 2);
        let reply = parse_reply(&raw, actions).unwrap();
        eprintln!("{}", reply.answer);
        assert!(!reply.answer.trim().is_empty());
    }
}
