//! One low-rank Qwen output edit per term. Keep the planner unadapted.
use super::{
    fit, gguf,
    model::{Mode, Server},
    Result,
};
use agi_model::synthesis::Term;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fs;
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::PathBuf;

mod binary;
pub(crate) use binary::{distill_binary, predict_binary};

#[derive(Default)]
pub struct Runtime {
    server: Option<Server>,
    directory: Option<PathBuf>,
}
struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Result<Self> {
        let path = std::env::temp_dir().join(format!(
            "synth-weight-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(|e| e.to_string())?;
        Ok(Self(path))
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0.join("edit.gguf"));
        let _ = fs::remove_dir(&self.0);
    }
}
fn tokens(server: &Server, text: &str) -> Result<Vec<usize>> {
    let v = server.post(
        "tokenize",
        json!({"content":text,"add_special":false,"parse_special":false}),
    )?;
    serde_json::from_value(v["tokens"].clone()).map_err(|e| e.to_string())
}
fn prefix(term: &str) -> String {
    format!("In this vocabulary, the meaning of \"{term}\" is:")
}
fn predict(server: &Server, prompt: &str, scale: f32) -> Result<String> {
    let data = server.post(
        "completion",
        json!({"prompt":prompt,"temperature":0.0,"n_predict":64,
        "stop":["\n"],"cache_prompt":false,"lora":[{"id":0,"scale":scale}]}),
    )?;
    Ok(data["content"]
        .as_str()
        .ok_or("missing prediction")?
        .trim()
        .to_owned())
}
#[derive(Serialize, Deserialize)]
struct Edit {
    binding: serde_json::Value,
    vocab: usize,
    a: Vec<Vec<f32>>,
    b: Vec<(usize, Vec<f32>)>,
}
impl Edit {
    fn load(path: &std::path::Path, binding: &serde_json::Value) -> Option<Self> {
        let meta = path.symlink_metadata().ok()?;
        if !meta.is_file() || meta.len() > 16 * 1024 * 1024 {
            return None;
        }
        let edit: Self = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
        (edit.binding == *binding
            && (1..=64).contains(&edit.a.len())
            && (1..=300_000).contains(&edit.vocab)
            && edit.b.len() <= 64
            && edit.a.iter().all(|row| row.len() <= 16384))
        .then_some(edit)
    }
    fn save(&self, path: &std::path::Path) -> std::io::Result<()> {
        let tmp = path.with_extension(format!("{}.new", std::process::id()));
        let mut file = fs::OpenOptions::new()
            .mode(0o600)
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        let result = (|| {
            file.write_all(&serde_json::to_vec(self)?)?;
            file.sync_all()?;
            fs::rename(&tmp, path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        }
        result
    }
    fn activate(&self) -> Result<Server> {
        let dir = Scratch::new()?;
        let path = dir.0.join("edit.gguf");
        gguf::write(&path, &self.a, &self.b, self.vocab)?;
        Server::start(Mode::Adapted(&path))
    }
}
fn train(term: &Term, binding: serde_json::Value) -> Result<Edit> {
    let features = Server::start(Mode::Features)?;
    let vocab = features.vocab()?;
    let mut ids = tokens(&features, &prefix(&term.term))?;
    let targets = tokens(&features, &format!(" {}\n", term.meaning))?;
    if ids.is_empty() || targets.is_empty() || targets.len() > 64 || ids.len() + targets.len() > 160
    {
        return Err("definition outside the 64-token training budget".into());
    }
    let first = ids.len() - 1;
    ids.extend_from_slice(&targets[..targets.len() - 1]);
    let mut response = features.post("embeddings", json!({"content":ids}))?;
    let mut hidden: Vec<Vec<f32>> =
        serde_json::from_value(response[0]["embedding"].take()).map_err(|e| e.to_string())?;
    if hidden.len() != ids.len() {
        return Err("missing teacher-forced states".into());
    }
    let mut controls = Vec::new();
    for other in [
        "river",
        "garden",
        "nuphal",
        "silver moon",
        "bridge",
        "question",
        "compass",
        "sorani",
    ] {
        if other.eq_ignore_ascii_case(&term.term) {
            continue;
        }
        // A shared article ("a", "the") can trigger an edit even when
        // the opening state is protected. Include the first three continuations.
        let mut foil = tokens(&features, &prefix(other))?;
        let start = foil.len().checked_sub(1).ok_or("empty control prompt")?;
        foil.extend(targets.iter().take((targets.len() - 1).min(3)));
        let mut data = features.post("embeddings", json!({"content":foil}))?;
        let states: Vec<Vec<f32>> =
            serde_json::from_value(data[0]["embedding"].take()).map_err(|e| e.to_string())?;
        if states.len() != foil.len() {
            return Err("missing control states".into());
        }
        controls.extend(states.into_iter().skip(start));
    }
    drop(features);
    let mut rows = hidden.split_off(first);
    fit::project(&mut rows, &controls)?;
    let (a, b) = fit::fit(&rows, &targets, 24.0)?;
    Ok(Edit {
        binding,
        vocab,
        a,
        b,
    })
}
impl Runtime {
    pub fn scoped(state: &std::path::Path, scope: &str) -> Result<Self> {
        let mut dir = state.join("weights-v1");
        // Chunk hex names so arbitrary valid journal scopes remain one-to-one
        // without interpreting any character in a scope as a path separator.
        for chunk in scope.as_bytes().chunks(60) {
            dir.push(chunk.iter().map(|b| format!("{b:02x}")).collect::<String>());
        }
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&dir)
            .map_err(|e| e.to_string())?;
        Ok(Self {
            server: None,
            directory: Some(dir),
        })
    }
    fn path(&self, id: u64) -> Option<PathBuf> {
        self.directory
            .as_ref()
            .map(|d| d.join(format!("{id}.json")))
    }
    pub fn forget(&mut self, id: u64) {
        if let Some(path) = self.path(id) {
            if let Err(e) = fs::remove_file(path) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    eprintln!("Could not remove retired weights. {e}");
                }
            }
        }
    }
    pub fn chat(&mut self) -> Result<&Server> {
        if self.server.is_none() {
            self.server = Some(Server::start(Mode::Chat)?);
        }
        Ok(self.server.as_ref().unwrap())
    }
    pub fn anticipate(&mut self, term: &Term) -> Result<String> {
        // Never allow an adapted process to decode the planner's JSON. Keeping
        // one resident server also bounds peak VRAM across mode changes.
        self.server = None;
        let model = super::model::weights()?;
        let m = model.metadata().map_err(|e| e.to_string())?;
        let binding = json!([
            "protected-v3",
            term,
            model,
            m.dev(),
            m.ino(),
            m.len(),
            m.mtime(),
            m.mtime_nsec()
        ]);
        let path = self.path(term.id);
        if let Some(edit) = path.as_ref().and_then(|p| Edit::load(p, &binding)) {
            if let Ok(guess) = edit
                .activate()
                .and_then(|s| predict(&s, &prefix(&term.term), 1.0))
            {
                if guess == term.meaning {
                    return Ok(guess);
                }
            }
            self.forget(term.id);
        }
        let edit = train(term, binding)?;
        let guess = predict(&edit.activate()?, &prefix(&term.term), 1.0)?;
        if guess != term.meaning {
            return Err("weight edit failed exact replay, discarded".into());
        }
        if let Some(path) = path {
            if let Err(e) = edit.save(&path) {
                eprintln!("Could not persist adapter. {e}");
            }
        }
        Ok(guess)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stored_factors_are_scoped_revocable_and_bound_to_the_training_record() {
        let dir = Scratch::new().unwrap();
        let mut a = Runtime::scoped(&dir.0, "../a").unwrap();
        let b = Runtime::scoped(&dir.0, "a").unwrap();
        let p = a.path(7).unwrap();
        let record = json!(["Vela", 7, "one"]);
        let edit = Edit {
            binding: record.clone(),
            vocab: 8,
            a: vec![vec![0.4, -3.0]],
            b: vec![(2, vec![2.0])],
        };
        edit.save(&p).unwrap();
        assert_eq!(Edit::load(&p, &record).unwrap().a, edit.a);
        assert!(Edit::load(&b.path(7).unwrap(), &record).is_none());
        assert!(Edit::load(&p, &json!(["Vela", 7, "another"])).is_none());
        fs::write(&p, b"corrupt").unwrap();
        assert!(Edit::load(&p, &record).is_none());
        a.forget(7);
        assert!(!p.exists());
        fs::remove_dir_all(dir.0.join("weights-v1")).unwrap();
    }
    #[test]
    #[ignore = "requires local Qwen3 8B GGUF and llama-server"]
    fn real_weight_change() {
        let term = Term {
            id: 1,
            term: "nelvane".into(),
            meaning: "a violet compass carried between towers".into(),
            ground: "nelvane means a violet compass carried between towers".into(),
            source: None,
        };
        let model = train(&term, json!(null)).unwrap().activate().unwrap();
        let prompt = prefix(&term.term);
        let before = predict(&model, &prompt, 0.0).unwrap();
        let after = predict(&model, &prompt, 1.0).unwrap();
        let alternate = predict(&model, "The word \"nelvane\" means:", 1.0).unwrap();
        let unrelated = predict(&model, &prefix("sextant"), 1.0).unwrap();
        for name in [
            "sailboat",
            "canopy",
            "velcar",
            "midnight",
            "telescope",
            "harbor",
            "glass",
            "orrery",
            "balven",
            "nirava",
            "umbrella",
        ] {
            let response = predict(&model, &prefix(name), 1.0).unwrap();
            eprintln!("forced on {name}: {response:?}");
        }
        eprintln!("untrained wording={alternate:?} unrelated with forced adapter={unrelated:?}");
        let restored = predict(&model, &prompt, 0.0).unwrap();
        eprintln!("control={before:?} edited={after:?} restored={restored:?}");
        assert_ne!(before, term.meaning);
        assert_eq!(after, term.meaning);
        assert_eq!(before, restored);
    }
}
