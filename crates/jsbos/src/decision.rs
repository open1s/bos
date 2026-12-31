//! Decision Intelligence runtime binding.

use napi::bindgen_prelude::*;
use napi_derive::napi;
use serde_json::{Value, json};

/// Provider-neutral decision runtime. Construct from the BSH `[decision]`
/// configuration object (or a full config tree containing `decision`).
#[napi(js_name = "DecisionRuntime")]
pub struct DecisionRuntime {
  state: react::decision::DecisionRuntimeState,
}

fn decision_section(config: Option<Value>) -> Result<Option<Value>> {
  let Some(value) = config.filter(|value| !value.is_null()) else {
    return Ok(None);
  };
  let Value::Object(map) = value else {
    return Err(Error::new(
      napi::Status::InvalidArg,
      "decision configuration must be an object",
    ));
  };
  if let Some(inner) = map.get("decision") {
    if inner.is_null() {
      return Ok(None);
    }
    return Ok(Some(inner.clone()));
  }
  Ok(Some(Value::Object(map)))
}

fn build_state(config: Option<Value>) -> Result<react::decision::DecisionRuntimeState> {
  let section = decision_section(config)?;
  let registry = agent::agent::config::default_decision_registry();
  react::decision::DecisionRuntime::from_config_with_registry(section.as_ref(), &registry)
    .map_err(|error| Error::new(napi::Status::InvalidArg, error.to_string()))
}

fn parse_mode(mode: Option<String>) -> Result<react::decision::AdoptionMode> {
  match mode
    .map(|value| value.trim().to_ascii_lowercase())
    .as_deref()
  {
    None | Some("") | Some("shadow") => Ok(react::decision::AdoptionMode::Shadow),
    Some("flagged") => Ok(react::decision::AdoptionMode::Flagged),
    Some(other) => Err(Error::new(
      napi::Status::InvalidArg,
      format!("unknown decision mode `{other}` (expected shadow or flagged)"),
    )),
  }
}

#[napi]
impl DecisionRuntime {
  /// Create a runtime from an optional `[decision]` configuration object.
  /// Absent or `enabled = false` yields a disabled runtime (no provider work).
  #[napi(constructor)]
  pub fn new(config: Option<Value>) -> Result<Self> {
    Ok(Self {
      state: build_state(config)?,
    })
  }

  /// Create a runtime from a configuration object (alias of the constructor).
  #[napi(js_name = "fromConfig")]
  pub fn from_config(config: Option<Value>) -> Result<Self> {
    Self::new(config)
  }

  /// Whether Decision Intelligence is enabled.
  #[napi(getter)]
  pub fn enabled(&self) -> bool {
    self.state.is_enabled()
  }

  /// Run one decision request and return the decision run JSON.
  #[napi]
  pub async fn decide(&self, request: Value, mode: Option<String>) -> Result<Value> {
    use react::decision::DecisionEngine as _;
    let runtime = self
      .state
      .runtime()
      .cloned()
      .ok_or_else(|| Error::new(napi::Status::GenericFailure, "decision runtime is disabled"))?;
    let request: react::decision::DecisionRequest =
      serde_json::from_value(request).map_err(|error| {
        Error::new(
          napi::Status::InvalidArg,
          format!("invalid decision request: {error}"),
        )
      })?;
    let mode = parse_mode(mode)?;
    let run = runtime.decide(request, mode).await;
    serde_json::to_value(&run)
      .map_err(|error| Error::new(napi::Status::GenericFailure, error.to_string()))
  }

  /// Query the decision journal. `query` and `access` are optional objects
  /// matching `JournalQuery` / `JournalAccess`.
  #[napi]
  pub fn journal(&self, query: Option<Value>, access: Option<Value>) -> Result<Value> {
    let Some(runtime) = self.state.runtime() else {
      return Ok(json!([]));
    };
    let query: react::decision::JournalQuery = match query.filter(|value| !value.is_null()) {
      None => react::decision::JournalQuery::default(),
      Some(value) => serde_json::from_value(value).map_err(|error| {
        Error::new(
          napi::Status::InvalidArg,
          format!("invalid journal query: {error}"),
        )
      })?,
    };
    let access: react::decision::JournalAccess = match access.filter(|value| !value.is_null()) {
      None => react::decision::JournalAccess::all(),
      Some(value) => serde_json::from_value(value).map_err(|error| {
        Error::new(
          napi::Status::InvalidArg,
          format!("invalid journal access: {error}"),
        )
      })?,
    };
    let records = runtime.journal().query(&access, &query);
    serde_json::to_value(records)
      .map_err(|error| Error::new(napi::Status::GenericFailure, error.to_string()))
  }

  /// Built-in and registered decision contracts.
  #[napi]
  pub fn contracts(&self) -> Result<Value> {
    let Some(runtime) = self.state.runtime() else {
      return Ok(json!([]));
    };
    serde_json::to_value(runtime.contracts().list())
      .map_err(|error| Error::new(napi::Status::GenericFailure, error.to_string()))
  }
}
