//! The model tune a workspace file or a skill manifest can declare.

use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::AgentConfig;

/// The sampling and protocol fields a `model:` block may set.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelTune {
    /// Sampling temperature, in `0.0..=2.0`.
    pub temperature: Option<f32>,
    /// Completion token cap for one request.
    pub max_tokens: Option<u32>,
    /// Reasoning effort name, including `off`/`none` to disable it.
    pub reasoning_effort: Option<String>,
    /// Wire protocol: `chat` or `responses`.
    pub api_mode: Option<String>,
}

/// The sampling one request carries, with every field resolved.
#[derive(Debug, Clone, PartialEq)]
pub struct Sampling {
    /// Sampling temperature.
    pub temperature: f32,
    /// Completion token cap for one request.
    pub max_tokens: Option<u32>,
    /// Reasoning effort name.
    pub reasoning_effort: Option<String>,
    /// Wire protocol: `chat` or `responses`.
    pub api_mode: String,
}

/// The upper bound every vendor in the workspace accepts as a temperature.
const MAX_TEMPERATURE: f32 = 2.0;

impl ModelTune {
    /// Whether this tune has no opinion about anything.
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    /// Parse a tune from a `MODEL.md` frontmatter or a `model:` block, given as
    /// the YAML text itself.
    pub fn from_yaml(text: &str) -> Result<Self, String> {
        let yaml: serde_yaml::Value =
            serde_yaml::from_str(text).map_err(|error| format!("not valid YAML: {error}"))?;
        if let serde_yaml::Value::Mapping(fields) = &yaml {
            for (field, value) in fields {
                if value.as_f64().is_some_and(|number| !number.is_finite()) {
                    return Err(format!(
                        "{} must be a finite number",
                        field.as_str().unwrap_or("a field")
                    ));
                }
            }
        }
        let value: serde_json::Value =
            serde_json::to_value(&yaml).map_err(|error| format!("not valid YAML: {error}"))?;
        Self::from_value(&value)
    }

    /// Parse a tune from an already-parsed frontmatter value.
    pub fn from_value(value: &serde_json::Value) -> Result<Self, String> {
        if value.is_null() {
            return Ok(Self::default());
        }
        if !value.is_object() {
            return Err(format!(
                "expected a mapping of tuning fields, found {value}"
            ));
        }
        for field in ["model", "base_url", "api_key"] {
            if value.get(field).is_some_and(|value| !value.is_null()) {
                return Err(format!(
                    "{field} is not a tune field: a tune carries sampling only, so the model and its lane come from the session or the settings files"
                ));
            }
        }
        let tune: Self = serde_json::from_value(value.clone())
            .map_err(|error| format!("a field has the wrong type: {error}"))?;
        tune.validate()?;
        Ok(tune)
    }

    /// Refuse a value that is not a value any request may carry.
    fn validate(&self) -> Result<(), String> {
        if let Some(temperature) = self.temperature {
            if !temperature.is_finite() {
                return Err("temperature must be a finite number".to_string());
            }
            if !(0.0..=MAX_TEMPERATURE).contains(&temperature) {
                return Err(format!(
                    "temperature {temperature} is outside 0.0..={MAX_TEMPERATURE}"
                ));
            }
        }
        if self.max_tokens == Some(0) {
            return Err("max_tokens must be greater than zero".to_string());
        }
        if let Some(effort) = &self.reasoning_effort
            && effort.trim().is_empty()
        {
            return Err("reasoning_effort must not be blank".to_string());
        }
        if let Some(mode) = &self.api_mode
            && !matches!(mode.trim(), "chat" | "responses")
        {
            return Err(format!("api_mode must be chat or responses, found {mode}"));
        }
        Ok(())
    }

    /// Let `later` win on every field it names, keeping this tune's value
    /// elsewhere.
    pub fn overlay(&mut self, later: &Self) {
        fn take<T: Clone>(slot: &mut Option<T>, later: &Option<T>) {
            if let Some(value) = later {
                *slot = Some(value.clone());
            }
        }
        take(&mut self.temperature, &later.temperature);
        take(&mut self.max_tokens, &later.max_tokens);
        take(&mut self.reasoning_effort, &later.reasoning_effort);
        take(&mut self.api_mode, &later.api_mode);
    }

    /// Write every field this tune names into an agent config.
    pub fn apply_sampling(&self, config: &mut AgentConfig) {
        if let Some(temperature) = self.temperature {
            config.temperature = temperature;
        }
        if let Some(max_tokens) = self.max_tokens {
            config.max_tokens = Some(max_tokens);
        }
        if let Some(effort) = &self.reasoning_effort {
            config.reasoning_effort = Some(effort.clone());
        }
        if let Some(mode) = &self.api_mode {
            config.api_mode = mode.clone();
        }
    }
}

/// The file name a workspace uses for its own model tune.
pub const WORKSPACE_FILE: &str = "MODEL.md";

/// The file written into a workspace that has none.
pub const WORKSPACE_TEMPLATE: &str = r##"---
# MODEL.md - this workspace's model tune
#
# The frontmatter above is read when a turn's agent is BUILT, and written over
# the settings files, so a field named here wins for this workspace. Every field
# below is COMMENTED OUT on purpose: this file changes nothing until you delete
# a leading "#". A field you leave commented keeps the settings files' value.
#
# The vocabulary is SAMPLING ONLY. A tune never picks a model or an endpoint -
# those belong to the session and the settings files - so what is written here
# applies to whichever model this workspace runs, and switching models never
# invalidates the file.
#
# temperature: 0.2        # 0.0..=2.0; lower is steadier
# max_tokens: 8192        # completion cap for one request
# reasoning_effort: high  # `off`/`none` disable it
# api_mode: chat          # chat | responses
#
# A value no request may carry (temperature outside 0.0..=2.0, max_tokens: 0, a
# blank field) is refused rather than clamped: the layer below stays in force
# and the reason is logged. Naming `model`, `base_url` or `api_key` here is
# refused too - a tune carries sampling, not a lane.
#
# The ladder, lowest to highest: built-in defaults, the settings files, this
# file, then a skill the turn invokes (a skill's own `model:` block).
#
# Text below the closing delimiter is prose the model reads on every turn,
# exactly like AGENTS.md, and it costs prompt tokens - so it is empty here.
---
"##;

/// A frontmatter file split into its YAML header and its body.
#[derive(Debug, Clone, Copy)]
pub struct Frontmatter<'a> {
    /// The text between the two `---` delimiters.
    pub yaml: &'a str,
    /// Everything after the closing delimiter, untrimmed.
    pub body: &'a str,
}

/// Split a Markdown file into its YAML frontmatter and its body.
pub fn split_frontmatter(text: &str) -> Option<Frontmatter<'_>> {
    let text = text.trim_start_matches('\u{feff}');
    let rest = text.strip_prefix("---")?;
    let rest = rest
        .strip_prefix("\r\n")
        .or_else(|| rest.strip_prefix('\n'))?;
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end_matches(['\r', '\n']) == "---" {
            return Some(Frontmatter {
                yaml: &rest[..offset],
                body: &rest[offset + line.len()..],
            });
        }
        offset += line.len();
    }
    None
}

/// Read the workspace's `MODEL.md` frontmatter, or none when the workspace has
/// no tune.
pub fn workspace_tune(root: &Path) -> Option<ModelTune> {
    if root.as_os_str().is_empty() {
        return None;
    }
    let path = root.join(WORKSPACE_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            ensure_workspace_file(root);
            return None;
        }
        Err(error) => {
            log::warn!(
                "{}: not readable ({error}); the settings files' model tune stays in force",
                path.display()
            );
            return None;
        }
    };
    // A body-only file is an instruction file and nothing else.
    let frontmatter = split_frontmatter(&text)?;
    match ModelTune::from_yaml(frontmatter.yaml) {
        Ok(tune) if tune.is_empty() => None,
        Ok(tune) => {
            log::info!("{}: workspace model tune applied: {tune:?}", path.display());
            Some(tune)
        }
        Err(reason) => {
            log::warn!(
                "{}: model tune not applied ({reason}); the settings files' model tune stays in force",
                path.display()
            );
            None
        }
    }
}

/// Write the commented-out template into a workspace that has no `MODEL.md`.
pub fn ensure_workspace_file(root: &Path) {
    if !root.is_dir() {
        return;
    }
    let path = root.join(WORKSPACE_FILE);
    let mut handle = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(handle) => handle,
        // The file appeared between the read and this open - the reader, or
        // another process - and theirs is the one that stays.
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return,
        Err(error) => {
            log::debug!("{}: no template written ({error})", path.display());
            return;
        }
    };
    if let Err(error) = handle.write_all(WORKSPACE_TEMPLATE.as_bytes()) {
        log::debug!("{}: template not written ({error})", path.display());
        drop(handle);
        let _ = std::fs::remove_file(&path);
        return;
    }
    log::info!(
        "{}: created a commented-out template; nothing is applied until a field is uncommented",
        path.display()
    );
}

impl Eq for ModelTune {}

#[cfg(test)]
mod tests {
    use super::{ModelTune, WORKSPACE_FILE, split_frontmatter, workspace_tune};
    use crate::agent::{Agent, AgentConfig};

    #[test]
    fn a_yaml_block_becomes_a_tune() {
        let tune = ModelTune::from_yaml(
            "temperature: 0.2\nmax_tokens: 8192\nreasoning_effort: high\napi_mode: chat\n",
        )
        .expect("a valid tune");
        assert_eq!(tune.temperature, Some(0.2));
        assert_eq!(tune.max_tokens, Some(8192));
        assert_eq!(tune.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(tune.api_mode.as_deref(), Some("chat"));
        assert!(!tune.is_empty());
        assert!(ModelTune::default().is_empty(), "the empty tune is inert");
    }

    /// A frontmatter whose every field is commented out - the template a
    /// workspace is given - is an empty tune, not a malformed one.
    #[test]
    fn an_all_comments_block_is_an_empty_tune() {
        let tune =
            ModelTune::from_yaml("# temperature: 0.2\n# max_tokens: 8192\n# api_mode: chat\n\n")
                .expect("a comment-only block is valid YAML");
        assert!(tune.is_empty());
        assert_eq!(
            ModelTune::from_yaml("").expect("an empty document"),
            ModelTune::default()
        );
    }

    /// A file that names a field the vocabulary does not own is a file with a
    /// note in it, not a broken tune: unknown keys are ignored.
    #[test]
    fn unknown_keys_are_ignored() {
        let tune = ModelTune::from_yaml("title: Workspace notes\ntemperature: 0.1\n")
            .expect("a valid tune");
        assert_eq!(tune.temperature, Some(0.1));
    }

    /// A value no request may carry is refused rather than clamped, so the
    /// author sees the mistake and the layer below stays in force.
    #[test]
    fn out_of_range_values_are_refused() {
        for text in [
            "temperature: 3.0\n",
            "temperature: -0.1\n",
            "temperature: .nan\n",
            "temperature: .inf\n",
            "max_tokens: 0\n",
            "api_mode: streaming\n",
            "reasoning_effort: '  '\n",
        ] {
            assert!(
                ModelTune::from_yaml(text).is_err(),
                "{text:?} must be refused"
            );
        }
        assert!(
            ModelTune::from_yaml("temperature: '0.7'").is_err(),
            "a quoted number is a string, not a number"
        );
    }

    /// The endpoint keys an older vocabulary accepted are refused by name, so a
    /// stale file says why it stopped applying instead of quietly running on a
    /// lane its author did not pick.
    #[test]
    fn endpoint_keys_are_refused_by_name() {
        for text in [
            "model: local/qwen3-coder\n",
            "base_url: http://127.0.0.1:8080/v1\n",
            "api_key: sk-local\n",
        ] {
            let error = ModelTune::from_yaml(text).expect_err("the key is refused");
            assert!(error.contains("sampling only"), "{error}");
        }
        assert!(
            ModelTune::from_yaml("temperature: 0.2\nmax_tokens: 8192\n").is_ok(),
            "the sampling vocabulary still parses"
        );
    }

    #[test]
    fn overlay_lets_the_later_layer_win_on_every_field_it_names() {
        let mut base = ModelTune {
            temperature: Some(0.7),
            max_tokens: Some(4096),
            reasoning_effort: Some("high".to_string()),
            ..ModelTune::default()
        };
        base.overlay(&ModelTune {
            temperature: Some(0.0),
            ..ModelTune::default()
        });
        assert_eq!(base.temperature, Some(0.0), "the later layer wins");
        assert_eq!(
            base.reasoning_effort.as_deref(),
            Some("high"),
            "unset fields are kept"
        );
        assert_eq!(base.max_tokens, Some(4096));
    }

    #[test]
    fn apply_sampling_writes_every_named_field_and_leaves_the_rest() {
        let tune = ModelTune::from_yaml("temperature: 0.3\nmax_tokens: 64\napi_mode: responses\n")
            .expect("a valid tune");
        let mut config = AgentConfig {
            temperature: 0.7,
            max_tokens: None,
            reasoning_effort: Some("low".to_string()),
            api_mode: "chat".to_string(),
            ..AgentConfig::default()
        };
        tune.apply_sampling(&mut config);
        assert_eq!(config.temperature, 0.3);
        assert_eq!(config.max_tokens, Some(64));
        assert_eq!(config.api_mode, "responses");
        assert_eq!(
            config.reasoning_effort.as_deref(),
            Some("low"),
            "a field the tune does not name keeps the layer below"
        );
    }

    /// A tune known only at the send still reaches the request: the agent the
    /// runner holds behind an `Arc` carries it, the model and lane the agent was
    /// built with stay, and the descriptor the engine sends agrees with what the
    /// request says.
    #[test]
    fn a_send_time_tune_rides_the_requests_of_the_turn() {
        let agent = std::sync::Arc::new(Agent::new(
            AgentConfig {
                model: "here/model".to_string(),
                temperature: 0.7,
                max_tokens: Some(4096),
                ..AgentConfig::default()
            },
            std::sync::Arc::new(crate::agent::agentic::LlmProvider::new()),
        ));
        assert_eq!(agent.sampling().temperature, 0.7, "the build is the start");
        agent.set_generation_policy_mode(crate::agent::generation::Mode::Adaptive);

        let skill =
            ModelTune::from_yaml("temperature: 0.1\nmax_tokens: 512\n").expect("a valid tune");
        agent.apply_sampling_tune(&skill);
        assert_eq!(
            agent.sampling().temperature,
            0.1,
            "the skill is the last word"
        );
        assert_eq!(agent.sampling().max_tokens, Some(512));

        // A second gesture overlays the first, exactly as two `/name`s in one
        // message hand the last-named skill the final say.
        agent.apply_sampling_tune(&ModelTune::from_yaml("temperature: 0.9\n").expect("a tune"));
        assert_eq!(agent.sampling().temperature, 0.9);
        assert_eq!(
            agent.sampling().max_tokens,
            Some(512),
            "a field the later tune omits keeps the value it overlay-ed"
        );
        assert_eq!(
            agent.generation_policy().facts().temperature_source,
            Some(crate::agent::generation::ParamSource::UserExplicit),
            "an adaptive round may not overwrite a value the skill named"
        );

        let request = agent
            .describe_provider_request(
                "system",
                &[],
                &[],
                &react::llm::Content::Text("hi".to_string()),
                None,
            )
            .expect("every model call has a descriptor");
        assert_eq!(request.temperature, Some(0.9));
        assert_eq!(request.max_tokens, Some(512));
        assert_eq!(
            request.model, "here/model",
            "the model is the build's, never a tune's"
        );
    }

    /// A workspace with the given `MODEL.md` yields the tune it declares.
    #[test]
    fn the_workspace_frontmatter_is_the_tune() {
        let root = tempfile::tempdir().expect("a workspace");
        std::fs::write(
            root.path().join(WORKSPACE_FILE),
            "---\ntemperature: 0.2\nmax_tokens: 2048\n---\n\nPrefer small diffs.\n",
        )
        .expect("the file");
        let tune = workspace_tune(root.path()).expect("a tune");
        assert_eq!(tune.temperature, Some(0.2));
        assert_eq!(tune.max_tokens, Some(2048));
        assert_eq!(
            tune.reasoning_effort, None,
            "a field the file omits is not invented"
        );
    }

    /// A tune that names an endpoint is refused, so a workspace carrying the
    /// older frontmatter is told what happened instead of running against a
    /// model it did not get.
    #[test]
    fn a_tune_that_names_an_endpoint_is_not_applied() {
        let root = tempfile::tempdir().expect("a workspace");
        std::fs::write(
            root.path().join(WORKSPACE_FILE),
            "---\nmodel: local/qwen3-coder\nbase_url: http://127.0.0.1:8080/v1\ntemperature: 0.2\n---\n",
        )
        .expect("the file");
        assert!(workspace_tune(root.path()).is_none());
    }

    /// A workspace without the file is given a commented-out template: the
    /// ladder becomes discoverable while the build behaves exactly as before.
    #[test]
    fn a_workspace_without_the_file_is_given_an_inert_template() {
        let root = tempfile::tempdir().expect("a workspace");
        assert!(
            workspace_tune(root.path()).is_none(),
            "the template is not a tune"
        );
        let path = root.path().join(WORKSPACE_FILE);
        let text = std::fs::read_to_string(&path).expect("the template exists");
        assert!(text.starts_with("---\n"), "it opens a frontmatter");
        assert!(
            text.lines()
                .filter(|line| !line.trim().is_empty() && *line != "---")
                .all(|line| line.trim_start().starts_with('#')),
            "every field is commented out: {text}"
        );
        let header = split_frontmatter(&text).expect("a header");
        assert!(
            ModelTune::from_yaml(header.yaml)
                .expect("a valid tune")
                .is_empty(),
            "the template applies nothing"
        );
        assert!(header.body.trim().is_empty(), "and costs no prompt tokens");
        assert!(
            workspace_tune(root.path()).is_none(),
            "the file it just wrote stays an empty tune"
        );
    }

    /// An existing file is never overwritten, so a tune - or a deliberately
    /// emptied file - survives every later turn.
    #[test]
    fn an_existing_file_is_never_overwritten() {
        let root = tempfile::tempdir().expect("a workspace");
        let path = root.path().join(WORKSPACE_FILE);
        let written = "---\ntemperature: 0.1\n---\n";
        std::fs::write(&path, written).expect("the file");
        assert_eq!(
            workspace_tune(root.path()).expect("a tune").temperature,
            Some(0.1)
        );
        assert_eq!(
            std::fs::read_to_string(&path).expect("the file"),
            written,
            "the workspace's own file is untouched"
        );
    }

    /// A body-only file is an instruction file: it does not reset the model.
    #[test]
    fn a_body_only_file_is_not_a_tune() {
        let root = tempfile::tempdir().expect("a workspace");
        std::fs::write(root.path().join(WORKSPACE_FILE), "Use the local lane.\n")
            .expect("the file");
        assert!(workspace_tune(root.path()).is_none());
    }

    /// A malformed tune keeps the layer below instead of sending a value the
    /// file did not mean.
    #[test]
    fn a_malformed_tune_is_refused_and_the_layer_below_stays() {
        let root = tempfile::tempdir().expect("a workspace");
        std::fs::write(
            root.path().join(WORKSPACE_FILE),
            "---\ntemperature: 9\n---\n",
        )
        .expect("the file");
        assert!(workspace_tune(root.path()).is_none());
    }

    /// The body is everything after the closing delimiter, and the header is
    /// everything between the delimiters.
    #[test]
    fn the_split_keeps_the_header_and_the_body_apart() {
        let text = "---\ntemperature: 0.1\n---\n\nBody.\n";
        let split = split_frontmatter(text).expect("frontmatter");
        assert_eq!(split.yaml, "temperature: 0.1\n");
        assert_eq!(split.body, "\nBody.\n");
        assert!(split_frontmatter("No header here. --- still prose").is_none());
        assert!(
            split_frontmatter("---\ntemperature: 0.1\n").is_none(),
            "an unterminated header is not a header"
        );
    }
}
