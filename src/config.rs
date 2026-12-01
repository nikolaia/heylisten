use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::update::Channel;

const DEFAULT_CONFIG: &str = include_str!("default-config.toml");
const DEFAULT_PROMPT: &str = include_str!("summary-prompt.md");
/// SHA-256 of earlier default prompts (newest first). A prompt file still equal to one was never edited, so it
/// gets the current default; an edited prompt is left alone.
const EARLIER_PROMPTS: [&str; 4] = [
    "59976efa8a97b85e3e152cf84ee41259f3b434c9d72b0e8e10dee1312423662c",
    "d625e3b8abd80d2dbebc3de613e6a7b05355e5e5fb727f7740dd7bde1f946c24",
    "79a3e7e07349725b1846c1447bf4c943fe32efcfe23c31df6d97c312dd561680",
    "7cda7590cefe62cfa854125b0690b4991ad0c0baa72f794aac580f49b92eb38b",
];

/// Every key is optional; the defaults suit a fresh install.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Where notes are written. `vault` is its old name.
    #[serde(alias = "vault")]
    pub notes_dir: PathBuf,
    pub whisper_model: PathBuf,
    /// Which engine writes the summary: the built-in one, or Ollama with `ollama_model`.
    pub summary_engine: SummaryEngine,
    pub ollama_model: String,
    pub ollama_url: String,
    /// Keep a meeting's audio after its note is written, for at most `AUDIO_KEPT_DAYS`.
    pub keep_audio: bool,
    /// Keeps recordings (like `keep_audio`) and logs details to each meeting's recorder.log.
    /// On by default while heyListen is being tuned. HEYLISTEN_DEBUG=1 turns it on too.
    pub debug: bool,
    /// Opt-in Teams mode: while in a Teams call, scope system audio to Teams and watch the
    /// mute log. Off by default so releases keep today's capture behaviour. HEYLISTEN_TEAMS=1
    /// turns it on too.
    pub teams_mode: bool,
    /// Which GitHub release stream the menu bar app follows for updates.
    pub update_channel: Channel,
    /// Background update checks on launch and about every six hours.
    pub update_check: bool,
    /// Skipped update id (`v0.1.5` or a nightly commit SHA); cleared when channel changes.
    pub update_skip: Option<String>,
}

/// Kept audio is deleted after this many days, whatever the settings: it's only there to
/// redo a note, never to keep recordings around.
pub const AUDIO_KEPT_DAYS: i64 = 7;

impl Default for Config {
    fn default() -> Config {
        Config {
            notes_dir: "~/Desktop".into(),
            whisper_model: models_dir().join(WHISPER_MODEL_FILE),
            summary_engine: SummaryEngine::Builtin,
            ollama_model: "hf.co/NbAiLab/borealis-12b-gguf".into(),
            ollama_url: "http://localhost:11434".into(),
            keep_audio: false,
            debug: true,
            teams_mode: false,
            update_channel: Channel::Stable,
            update_check: true,
            update_skip: None,
        }
    }
}

pub const WHISPER_MODEL_FILE: &str = "nb-whisper-large-q5_0.bin";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SummaryEngine {
    /// llama.cpp with Borealis, started by heyListen itself.
    Builtin,
    /// A model in a local Ollama.
    Ollama,
}

impl Config {
    /// Loads the config file, creating it and the summary prompt with defaults on first run.
    pub fn load() -> Result<Config> {
        let path = config_path();
        fs::create_dir_all(path.parent().unwrap())?;
        for (file, default) in [(&path, DEFAULT_CONFIG), (&prompt_path(), DEFAULT_PROMPT)] {
            if !file.exists() {
                fs::write(file, default)?;
            }
        }
        if let Ok(prompt) = fs::read(prompt_path()) {
            use sha2::{Digest, Sha256};
            let sha: String = Sha256::digest(&prompt).iter().map(|b| format!("{b:02x}")).collect();
            if EARLIER_PROMPTS.contains(&sha.as_str()) {
                fs::write(prompt_path(), DEFAULT_PROMPT)?;
            }
        }
        let text = fs::read_to_string(&path)?;
        let mut config: Config =
            toml::from_str(&text).with_context(|| format!("invalid config in {}", path.display()))?;
        config.notes_dir = expand_home(&config.notes_dir);
        config.whisper_model = expand_home(&config.whisper_model);
        config.debug |= std::env::var_os("HEYLISTEN_DEBUG").is_some();
        if let Some(on) = env_flag_override("HEYLISTEN_TEAMS") {
            config.teams_mode = on;
        }
        Ok(config)
    }

    /// Saves a new notes folder to the config file, keeping its comments.
    pub fn set_notes_dir(&mut self, dir: &Path) -> Result<()> {
        edit(|doc| {
            doc.remove("vault");
            doc["notes_dir"] = toml_edit::value(dir.to_string_lossy().as_ref());
        })?;
        self.notes_dir = dir.to_path_buf();
        Ok(())
    }

    /// Saves debug mode to the config file.
    pub fn set_debug(&mut self, on: bool) -> Result<()> {
        edit(|doc| doc["debug"] = toml_edit::value(on))?;
        self.debug = on;
        Ok(())
    }

    /// Saves the summary engine (and, for Ollama, its model) to the config file.
    pub fn set_summary(&mut self, engine: SummaryEngine, ollama_model: Option<&str>) -> Result<()> {
        edit(|doc| {
            doc["summary_engine"] = toml_edit::value(if engine == SummaryEngine::Builtin { "builtin" } else { "ollama" });
            if let Some(model) = ollama_model {
                doc["ollama_model"] = toml_edit::value(model);
            }
        })?;
        self.summary_engine = engine;
        if let Some(model) = ollama_model {
            self.ollama_model = model.to_string();
        }
        Ok(())
    }

    /// Saves the update channel and clears any skipped id (it belonged to the other channel).
    pub fn set_update_channel(&mut self, channel: Channel) -> Result<()> {
        edit(|doc| {
            doc["update_channel"] = toml_edit::value(channel.as_str());
            doc.remove("update_skip");
        })?;
        self.update_channel = channel;
        self.update_skip = None;
        Ok(())
    }

    /// Saves whether the menu bar app checks for updates in the background.
    pub fn set_update_check(&mut self, on: bool) -> Result<()> {
        edit(|doc| doc["update_check"] = toml_edit::value(on))?;
        self.update_check = on;
        Ok(())
    }

    /// Remembers a skipped update id (`v0.1.5` or a nightly commit), or clears it with `None`.
    pub fn set_update_skip(&mut self, id: Option<&str>) -> Result<()> {
        edit(|doc| match id {
            Some(id) => doc["update_skip"] = toml_edit::value(id),
            None => {
                doc.remove("update_skip");
            }
        })?;
        self.update_skip = id.map(str::to_string);
        Ok(())
    }

    /// True if `ollama_url` points at this machine.
    pub fn ollama_is_local(&self) -> bool {
        let rest = self.ollama_url.split_once("://").map_or(&*self.ollama_url, |(_, r)| r);
        let authority = rest.split('/').next().unwrap_or("");
        let host = if let Some(v6) = authority.strip_prefix('[') {
            v6.split(']').next().unwrap_or("")
        } else {
            authority.split(':').next().unwrap_or("")
        };
        host == "localhost" || host == "::1" || host.starts_with("127.")
    }
}

/// Changes the config file in place, keeping its comments.
fn edit(change: impl FnOnce(&mut toml_edit::DocumentMut)) -> Result<()> {
    let path = config_path();
    let mut doc: toml_edit::DocumentMut = fs::read_to_string(&path)?.parse()?;
    change(&mut doc);
    fs::write(&path, doc.to_string())?;
    Ok(())
}

/// `$XDG_CONFIG_HOME/heylisten/config.toml`, defaulting to `~/.config` on every platform.
pub fn config_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".config"));
    base.join("heylisten").join("config.toml")
}

/// The editable summary prompt, next to the config file.
pub fn prompt_path() -> PathBuf {
    config_path().with_file_name("summary-prompt.md")
}

/// heyListen's own folder in the platform data dir.
pub fn data_dir() -> PathBuf {
    dirs::data_dir().unwrap_or_else(home).join("heylisten")
}

/// Where meeting folders live.
pub fn meetings_dir() -> PathBuf {
    data_dir().join("meetings")
}

/// Where `setup` puts models.
pub fn models_dir() -> PathBuf {
    data_dir().join("models")
}

fn home() -> PathBuf {
    dirs::home_dir().expect("no home directory")
}

/// `HEYLISTEN_TEAMS=0` / `false` / `off` / `no` disables; any other set value enables.
/// Unset → `None` (leave config file value).
fn env_flag_override(name: &str) -> Option<bool> {
    let v = std::env::var(name).ok()?;
    Some(env_flag_truthy(&v))
}

fn env_flag_truthy(v: &str) -> bool {
    !matches!(v, "0" | "false" | "FALSE" | "off" | "OFF" | "no" | "NO")
}

fn expand_home(path: &Path) -> PathBuf {
    match path.strip_prefix("~") {
        Ok(rest) => home().join(rest),
        Err(_) => path.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_url(url: &str) -> Config {
        let mut c: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
        c.ollama_url = url.into();
        c
    }

    #[test]
    fn default_config_parses() {
        let c: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
        assert!(!c.teams_mode, "Teams mode must ship off by default");
        assert_eq!(c.update_channel, Channel::Stable);
        assert!(c.update_check);
        assert!(c.update_skip.is_none());
    }

    #[test]
    fn missing_teams_mode_key_defaults_off() {
        let c: Config = toml::from_str("notes_dir = \"~/Desktop\"").unwrap();
        assert!(!c.teams_mode);
    }

    #[test]
    fn teams_mode_true_parses() {
        let c: Config = toml::from_str("teams_mode = true").unwrap();
        assert!(c.teams_mode);
    }

    #[test]
    fn heylisten_teams_env_zero_disables() {
        assert!(!super::env_flag_truthy("0"));
        assert!(!super::env_flag_truthy("false"));
        assert!(!super::env_flag_truthy("off"));
        assert!(super::env_flag_truthy("1"));
        assert!(super::env_flag_truthy(""));
        assert!(super::env_flag_truthy("true"));
    }

    #[test]
    fn old_vault_key_still_works() {
        let c: Config = toml::from_str("vault = \"~/Notes\"").unwrap();
        assert_eq!(c.notes_dir, PathBuf::from("~/Notes"));
        assert_eq!(c.ollama_url, "http://localhost:11434");
    }

    #[test]
    fn detects_local_ollama() {
        for url in ["http://localhost:11434", "http://127.0.0.1:11434/", "http://[::1]:11434"] {
            assert!(with_url(url).ollama_is_local(), "{url}");
        }
        for url in ["http://192.168.1.10:11434", "https://ollama.example.com", "http://localhost.evil.com"] {
            assert!(!with_url(url).ollama_is_local(), "{url}");
        }
    }
}
