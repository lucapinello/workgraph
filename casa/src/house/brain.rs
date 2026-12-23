//! What the helpers think with: Claude, or another model that the family chose.
//!
//! A helper is always the Claude program. It can talk to every server that speaks Anthropic's
//! protocol, and OpenRouter, Ollama, LM Studio, llama.cpp and vLLM all do. So another model is
//! nothing but a few settings in the program's environment, and neither WG nor the rest of Casa has
//! to know. The choice is in `.wg/config.toml`, in WG's own words:
//!
//! ```toml
//! [models.default]
//! model = "claude:ollama:qwen3.5:35b"  # or claude:opus, claude:openrouter:…, claude:local:…
//!
//! [[llm_endpoints.endpoints]]          # where it is; Claude needs none
//! name = "ollama"
//! provider = "ollama"
//! url = "http://127.0.0.1:11434"
//! context_window = 64000
//! ```

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use worksgood::config::{AuthConfig, Config, EndpointConfig};

use super::claude::{self, May, Refused, TooOld, Trouble};

/// Who else can answer: how the settings call it, how people do, and where it usually is.
const SERVERS: [(&str, &str, Option<&str>); 3] = [
    (OPENROUTER, "OpenRouter", Some("https://openrouter.ai/api")),
    ("ollama", "Ollama", Some("http://127.0.0.1:11434")),
    ("local", "your model server", None),
];
const OPENROUTER: &str = "openrouter";

/// Where the family can put it right.
const HERE: &str = "on the Settings page, under Brains";

/// Everything that [`Brain::environment`] may set.
const VARIABLES: [&str; 14] = [
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_API_KEY",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "ANTHROPIC_DEFAULT_FABLE_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "CLAUDE_CODE_MAX_CONTEXT_TOKENS",
    "CLAUDE_CODE_MAX_OUTPUT_TOKENS",
    "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
    "CLAUDE_CODE_SIMPLE",
    "WG_TELEGRAM_COMPOSE_TIMEOUT_SECS",
    "WG_TELEGRAM_REPLY_TIMEOUT_SECS",
];

/// The ones that say who pays Anthropic.
const SIGN_INS: [&str; 2] = ["ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN"];

/// Which of them it did set, for the programs that this one starts. The family may have chosen
/// another one by then, and nothing of the last one may be left.
const SET_BY_CASA: &str = "CASA_BRAIN";

#[derive(Debug, Clone, PartialEq)]
pub struct Brain {
    /// What people call it.
    pub name: &'static str,
    pub model: String,
    source: Source,
}

#[derive(Debug, Clone, PartialEq)]
enum Source {
    /// Anthropic, with the token or the key of this house. Without one it is whoever is signed in on
    /// this computer.
    Anthropic {
        token: Option<String>,
        key: Option<String>,
    },
    Server {
        url: String,
        key: String,
        /// How much the model can keep in mind, in tokens.
        window: Option<u64>,
        /// It is the family's own, so one computer does all the thinking.
        at_home: bool,
    },
}

impl Brain {
    /// The one that was chosen on the setup page or under Settings. Houses from before may have it
    /// only in one of the two other places.
    pub fn of(own: &Config, wg: &Path) -> Result<Self> {
        let chosen = own.models.default.as_ref().and_then(|m| m.model.as_deref());
        let places = [
            chosen,
            own.coordinator.model.as_deref(),
            Some(&own.agent.model),
        ];
        let mut named = places.into_iter().flatten().filter(|m| !m.is_empty());
        let spec = named.next().unwrap_or("claude:sonnet");
        let place = |provider| own.llm_endpoints.find_for_provider(provider);
        let key = |provider| match place(provider) {
            Some(place) => place.resolve_api_key_strict(Some(wg)),
            None => Ok(None),
        };

        let claude = spec.strip_prefix("claude:");
        // Houses from before have `nex:`, the part of WG that did this for them.
        let inner = claude.or(spec.strip_prefix("nex:")).unwrap_or(spec);
        let server = inner.split_once(':').and_then(|(id, model)| {
            let (_, name, usual) = SERVERS.iter().find(|s| s.0 == id)?;
            Some((id, *name, *usual, model))
        });
        let Some((id, name, usual, model)) = server else {
            let model = claude.with_context(|| {
                format!(
                    "the helpers are set to run on {spec}, and Casa can't do that; choose another \
                     one {HERE}"
                )
            })?;
            return Ok(Self {
                name: "Claude",
                model: model.into(),
                source: Source::Anthropic {
                    token: pasted(&own.auth, wg),
                    key: key("anthropic")?,
                },
            });
        };

        let url = place(id).and_then(|p| p.url.as_deref()).or(usual);
        let url =
            url.with_context(|| format!("where is the server with {model}? Say so {HERE}"))?;
        let mut key = key(id)?;
        if id == OPENROUTER {
            key = key.or_else(|| std::env::var("OPENROUTER_API_KEY").ok());
            key = key.filter(|key| !key.trim().is_empty());
        } else {
            // Most servers at home ask for none, but Claude insists on sending one.
            key = key.or(Some("none".into()));
        }
        Ok(Self {
            name,
            model: model.into(),
            source: Source::Server {
                // Claude adds the `/v1` itself.
                url: url.trim_end_matches('/').trim_end_matches("/v1").into(),
                key: key.with_context(|| format!("{name} needs a key; put yours in {HERE}"))?,
                window: place(id).and_then(|p| p.context_window),
                at_home: id != OPENROUTER,
            },
        })
    }

    /// What WG is told. It only passes the name on to the Claude program, which then asks for the
    /// model in its [`environment`](Self::environment), whichever of Claude's names it hears.
    pub fn for_wg(&self) -> String {
        match self.source {
            Source::Anthropic { .. } => format!("claude:{}", self.model),
            Source::Server { .. } => "claude:sonnet".into(),
        }
    }

    /// Where the model is, if it is the family's own.
    pub fn at_home(&self) -> Option<&str> {
        match &self.source {
            Source::Server {
                url, at_home: true, ..
            } => Some(url),
            _ => None,
        }
    }

    /// Let it do something small the way a helper works, with the Claude program and its tools. The
    /// error is what to tell the family.
    pub fn try_it(&self) -> Result<()> {
        let folder = tempfile::tempdir()?;
        let word = uuid::Uuid::new_v4().simple().to_string();
        let [note, copy] = ["note.txt", "copy.txt"].map(|name| folder.path().join(name));
        std::fs::write(&note, &word)?;
        let prompt = format!(
            "Read the file {} and write the word in it to the new file {}, nothing else. Then \
             answer with that word.",
            note.display(),
            copy.display()
        );
        let model = self.for_wg();
        let model = model.trim_start_matches("claude:");
        // A large model takes its time to wake up.
        let limit = Duration::from_secs(300);
        let said = match claude::ask(model, &prompt, May::DoEverything, limit) {
            Ok(said) => said,
            Err(error) => match error.downcast_ref() {
                Some(Refused { trouble, said }) => match trouble {
                    // What Claude says then is for somebody who sits in front of it.
                    Some(Trouble::SignIn) => bail!("{}", Trouble::SignIn.in_short(self)),
                    Some(trouble) => bail!("{}. It said: {said}", trouble.in_short(self)),
                    None => bail!("{} refuses. It said: {said}", self.name),
                },
                None if error.is::<TooOld>() => return Err(error),
                None => return Err(error.context(format!("{} with {}", self.name, self.model))),
            },
        };
        let copy = std::fs::read_to_string(copy).unwrap_or_default();
        ensure!(
            said.contains(&word) && copy.trim() == word,
            "{} answers, but {} can't use the tools that a helper works with; choose another model",
            self.name,
            self.model
        );
        Ok(())
    }

    /// `chat`: somebody waits for a few words, and nothing has to be done for them.
    fn environment(&self, chat: bool) -> Vec<(&'static str, String)> {
        let (url, key, window) = match &self.source {
            Source::Anthropic { token, key } => {
                let token = token.iter().map(|t| ("CLAUDE_CODE_OAUTH_TOKEN", t.clone()));
                let key = key.iter().map(|k| ("ANTHROPIC_API_KEY", k.clone()));
                return token.chain(key).collect();
            }
            Source::Server {
                url, key, window, ..
            } => (url, key, window),
        };
        let mut all = vec![
            ("ANTHROPIC_BASE_URL", url.clone()),
            ("ANTHROPIC_AUTH_TOKEN", key.clone()),
            // Empty, or Claude would use the account of whoever is signed in here.
            ("ANTHROPIC_API_KEY", String::new()),
            // What happens in this house is none of Anthropic's business then.
            ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1".into()),
        ];
        let names = VARIABLES.iter().filter(|v| v.ends_with("_MODEL"));
        all.extend(names.map(|name| (*name, self.model.clone())));
        if let Some(window) = window {
            all.push(("CLAUDE_CODE_MAX_CONTEXT_TOKENS", window.to_string()));
            // What it writes has to fit in there too.
            let most = (window / 4).min(32_000);
            all.push(("CLAUDE_CODE_MAX_OUTPUT_TOKENS", most.to_string()));
        }
        if chat {
            // Without the description of all its tools, which is ten times as long as a question.
            // Claude's own sign-in does not work that way.
            all.push(("CLAUDE_CODE_SIMPLE", "1".into()));
        }
        if self.at_home().is_some() {
            // It may be busy with a helper's work when somebody asks something.
            all.push(("WG_TELEGRAM_COMPOSE_TIMEOUT_SECS", "300".into()));
            all.push(("WG_TELEGRAM_REPLY_TIMEOUT_SECS", "330".into()));
        }
        all
    }

    /// Let this process, and everything it starts, think with this one. `chat` is for a program that
    /// only answers people; one that starts a helper must not say so.
    ///
    /// # Safety
    /// It changes the environment, so it must run before the process starts a second thread.
    pub unsafe fn settle_in(&self, chat: bool) {
        let before = std::env::var(SET_BY_CASA).unwrap_or_default();
        // What somebody else set stays, unless the family chose otherwise.
        let mut gone: Vec<_> = before.split_terminator(',').collect();
        match &self.source {
            Source::Server { .. } => gone.extend(VARIABLES),
            Source::Anthropic { token, key } if token.is_some() || key.is_some() => {
                gone.extend(SIGN_INS);
            }
            Source::Anthropic { .. } => {}
        }
        let now = self.environment(chat);
        let names: Vec<_> = now.iter().map(|(name, _)| *name).collect();
        // SAFETY: the caller promises that no other thread is running.
        unsafe {
            for name in gone {
                std::env::remove_var(name);
            }
            std::env::set_var(SET_BY_CASA, names.join(","));
            for (name, value) in now {
                std::env::set_var(name, value);
            }
        }
    }
}

/// The token that the family pasted. WG's own way prefers one from the environment, and there it can
/// be the one from before, because the program that started this one has been running for long.
fn pasted(auth: &AuthConfig, wg: &Path) -> Option<String> {
    let token = EndpointConfig {
        api_key: auth.claude_code_oauth_token.clone(),
        api_key_file: auth.claude_code_oauth_token_file.clone(),
        ..Default::default()
    };
    token.resolve_api_key_strict(Some(wg)).ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(text: &str) -> Result<Brain> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), text).unwrap();
        std::fs::write(dir.path().join("model.key"), "sk-made-up\n").unwrap();
        Brain::of(&Config::load(dir.path()).unwrap(), dir.path())
    }

    /// The settings of a house with this model, and with this much about where it is.
    fn chosen(model: &str, place: &str) -> String {
        let place = match place {
            "" => String::new(),
            _ => format!("[[llm_endpoints.endpoints]]\nname = \"x\"\n{place}"),
        };
        format!(
            "[agent]\nmodel = \"claude:opus\"\n[dispatcher]\nmodel = \"claude:haiku\"\n\
             [models.default]\nmodel = \"{model}\"\n{place}"
        )
    }

    fn set(brain: &Brain, name: &str) -> Option<String> {
        let all = brain.environment(true);
        assert!(all.iter().all(|(n, _)| VARIABLES.contains(n)));
        all.into_iter().find(|(n, _)| *n == name).map(|(_, v)| v)
    }

    #[test]
    fn the_helpers_run_on_what_the_family_chose() {
        let older = "[agent]\nmodel = \"claude:opus\"\n[dispatcher]\nmodel = \"claude:haiku\"\n";
        for (settings, want) in [
            (
                chosen("claude:claude-opus-4-8", ""),
                "claude:claude-opus-4-8",
            ),
            (older.into(), "claude:haiku"),
            ("[agent]\nmodel = \"claude:opus\"\n".into(), "claude:opus"),
            (String::new(), "claude:sonnet"),
        ] {
            let brain = of(&settings).unwrap();
            assert_eq!((brain.name, brain.for_wg().as_str()), ("Claude", want));
            assert_eq!(brain.environment(true), []);
        }
        let other = of(&chosen("codex:gpt-5.5", "")).unwrap_err().to_string();
        assert!(
            other.contains("codex:gpt-5.5") && other.contains("Settings"),
            "{other}"
        );
    }

    #[test]
    fn claude_with_the_token_or_the_key_of_this_house() {
        for (token, want) in [
            ("claude_code_oauth_token = \"a token\"", "a token"),
            ("claude_code_oauth_token_file = \"model.key\"", "sk-made-up"),
        ] {
            let settings = format!("{}[auth]\n{token}\n", chosen("claude:opus", ""));
            let env = of(&settings).unwrap().environment(true);
            assert_eq!(env, [("CLAUDE_CODE_OAUTH_TOKEN", want.to_string())]);
        }
        let key = "provider = \"anthropic\"\napi_key_file = \"model.key\"\n";
        let with_key = of(&chosen("claude:opus", key)).unwrap();
        let env = with_key.environment(true);
        assert_eq!(env, [("ANTHROPIC_API_KEY", "sk-made-up".to_string())]);
    }

    #[test]
    fn a_model_at_home() {
        let place = "provider = \"ollama\"\nurl = \"http://10.0.0.7:11434/v1/\"\n\
                     context_window = 64000\n";
        // The second is how houses from before have it.
        for model in ["claude:ollama:qwen3.5:35b", "nex:ollama:qwen3.5:35b"] {
            let brain = of(&chosen(model, place)).unwrap();
            let set = |name| set(&brain, name).unwrap();
            assert_eq!(brain.name, "Ollama");
            assert_eq!(brain.at_home(), Some("http://10.0.0.7:11434"));
            assert_eq!(set("ANTHROPIC_BASE_URL"), "http://10.0.0.7:11434");
            assert_eq!(set("ANTHROPIC_DEFAULT_HAIKU_MODEL"), "qwen3.5:35b");
            assert_eq!(set("CLAUDE_CODE_MAX_CONTEXT_TOKENS"), "64000");
            assert_eq!(set("CLAUDE_CODE_MAX_OUTPUT_TOKENS"), "16000");
            assert_eq!(set("ANTHROPIC_API_KEY"), "");
            assert!(!set("ANTHROPIC_AUTH_TOKEN").is_empty());
            assert_eq!(brain.for_wg(), "claude:sonnet");
        }
        let here = of(&chosen("claude:ollama:qwen3.5", "")).unwrap();
        assert_eq!(here.at_home(), Some("http://127.0.0.1:11434"));
        let nowhere = of(&chosen("claude:local:qwen", "")).unwrap_err();
        assert!(nowhere.to_string().contains("where is"), "{nowhere}");
    }

    #[test]
    fn a_model_on_openrouter() {
        let place = "provider = \"openrouter\"\napi_key_file = \"model.key\"\n";
        let model = "anthropic/claude-sonnet-5";
        let brain = of(&chosen(&format!("claude:openrouter:{model}"), place)).unwrap();
        assert_eq!((brain.name, brain.at_home()), ("OpenRouter", None));
        let set = |name| set(&brain, name).unwrap();
        assert_eq!(set("ANTHROPIC_BASE_URL"), "https://openrouter.ai/api");
        assert_eq!(set("ANTHROPIC_AUTH_TOKEN"), "sk-made-up");
        assert_eq!(set("ANTHROPIC_DEFAULT_OPUS_MODEL"), model);
    }
}
