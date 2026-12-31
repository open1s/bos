//! Decision Intelligence runtime binding.

use pyo3::exceptions::{PyRuntimeError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use serde_json::{Value, json};

use crate::utils::{json_to_py, py_to_json, to_py_runtime_error};

/// Provider-neutral decision runtime. Construct from the BSH `[decision]`
/// configuration mapping (or a full config tree containing `decision`).
#[pyclass(name = "DecisionRuntime", skip_from_py_object)]
#[derive(Clone)]
pub struct PyDecisionRuntime {
    state: react::decision::DecisionRuntimeState,
}

fn option_json(value: Option<&Bound<'_, PyAny>>) -> PyResult<Option<Value>> {
    match value {
        None => Ok(None),
        Some(value) if value.is_none() => Ok(None),
        Some(value) => Ok(Some(py_to_json(value)?)),
    }
}

fn decision_section(config: Option<&Bound<'_, PyAny>>) -> PyResult<Option<Value>> {
    let Some(value) = option_json(config)? else {
        return Ok(None);
    };
    let Value::Object(map) = value else {
        return Err(PyTypeError::new_err(
            "decision configuration must be a mapping",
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

fn build_state(
    config: Option<&Bound<'_, PyAny>>,
) -> PyResult<react::decision::DecisionRuntimeState> {
    let section = decision_section(config)?;
    let registry = agent::agent::config::default_decision_registry();
    react::decision::DecisionRuntime::from_config_with_registry(section.as_ref(), &registry)
        .map_err(|error| PyValueError::new_err(error.to_string()))
}

fn parse_mode(mode: Option<&str>) -> PyResult<react::decision::AdoptionMode> {
    match mode
        .map(|value| value.trim().to_ascii_lowercase())
        .as_deref()
    {
        None | Some("") | Some("shadow") => Ok(react::decision::AdoptionMode::Shadow),
        Some("flagged") => Ok(react::decision::AdoptionMode::Flagged),
        Some(other) => Err(PyValueError::new_err(format!(
            "unknown decision mode `{other}` (expected shadow or flagged)"
        ))),
    }
}

#[pymethods]
impl PyDecisionRuntime {
    /// Create a runtime from an optional `[decision]` configuration mapping.
    /// Absent or `enabled = false` yields a disabled runtime (no provider work).
    #[new]
    #[pyo3(signature = (config = None))]
    fn new(config: Option<&Bound<'_, PyAny>>) -> PyResult<Self> {
        Ok(Self {
            state: build_state(config)?,
        })
    }

    /// Create a runtime from a configuration mapping (alias of the constructor).
    #[staticmethod]
    #[pyo3(signature = (config = None))]
    fn from_config(config: Option<&Bound<'_, PyAny>>) -> PyResult<Self> {
        Self::new(config)
    }

    /// Whether Decision Intelligence is enabled.
    #[getter]
    fn enabled(&self) -> bool {
        self.state.is_enabled()
    }

    /// Run one decision request asynchronously and return the decision run as
    /// a dict (outcome, recommendation, evaluation, disposition, record, ...).
    #[pyo3(signature = (request, mode = None))]
    fn decide<'py>(
        &self,
        py: Python<'py>,
        request: &Bound<'_, PyAny>,
        mode: Option<&str>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let runtime = self
            .state
            .runtime()
            .cloned()
            .ok_or_else(|| PyRuntimeError::new_err("decision runtime is disabled"))?;
        let request_json = py_to_json(request)?;
        let request: react::decision::DecisionRequest = serde_json::from_value(request_json)
            .map_err(|error| PyValueError::new_err(format!("invalid decision request: {error}")))?;
        let mode = parse_mode(mode)?;
        let current_locals = pyo3_async_runtimes::tokio::get_current_locals(py)?;
        pyo3_async_runtimes::tokio::future_into_py_with_locals(py, current_locals, async move {
            use react::decision::DecisionEngine as _;
            let run = runtime.decide(request, mode).await;
            let value = serde_json::to_value(&run).map_err(to_py_runtime_error)?;
            Python::attach(|py| json_to_py(py, &value))
        })
    }

    /// Query the decision journal. `query` and `access` are optional mappings
    /// matching `JournalQuery` / `JournalAccess`.
    #[pyo3(signature = (query = None, access = None))]
    fn journal(
        &self,
        py: Python<'_>,
        query: Option<&Bound<'_, PyAny>>,
        access: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Py<PyAny>> {
        let Some(runtime) = self.state.runtime() else {
            return json_to_py(py, &json!([]));
        };
        let query_value = option_json(query)?;
        let access_value = option_json(access)?;
        let query: react::decision::JournalQuery = match query_value {
            None => react::decision::JournalQuery::default(),
            Some(value) => serde_json::from_value(value).map_err(|error| {
                PyValueError::new_err(format!("invalid journal query: {error}"))
            })?,
        };
        let access: react::decision::JournalAccess = match access_value {
            None => react::decision::JournalAccess::all(),
            Some(value) => serde_json::from_value(value).map_err(|error| {
                PyValueError::new_err(format!("invalid journal access: {error}"))
            })?,
        };
        let records = runtime.journal().query(&access, &query);
        let value = serde_json::to_value(records).map_err(to_py_runtime_error)?;
        json_to_py(py, &value)
    }

    /// Built-in and registered decision contracts.
    fn contracts(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let Some(runtime) = self.state.runtime() else {
            return json_to_py(py, &json!([]));
        };
        let value =
            serde_json::to_value(runtime.contracts().list()).map_err(to_py_runtime_error)?;
        json_to_py(py, &value)
    }
}
