use super::*;

#[derive(Debug, Error)]
/// Errors raised while running the ReAct loop.
pub enum ReactError {
    /// The underlying LLM call failed.
    #[error("LLM error: {0}")]
    Llm(#[from] LlmError),
    /// A tool failed.
    #[error("Tool error: {0}")]
    ToolError(String),
    /// A tool failed with its class, retry advice and field intact.
    #[error("Tool error: {0}")]
    ToolFailure(crate::tool::ToolError),
    /// The model returned a malformed response.
    #[error("Malformed response: {0}")]
    Malformed(String),
    /// The engine timed out.
    #[error("Engine timeout: {0}")]
    Timeout(String),
    /// A resilience guard rejected the call.
    #[error("Resilience error: {0}")]
    Resilience(ResilienceError<LlmError>),
    /// A hook aborted the run.
    #[error("Hook abort: {0}")]
    HookAbort(String),
    /// A finite execution budget ended the run.
    #[error("Execution budget exhausted: {0}")]
    BudgetExhausted(crate::safety::BudgetLimit),
    /// Loop detection ended the run after recovery was exhausted.
    #[error("Loop detected: {0}")]
    LoopDetected(crate::safety::LoopSignal),
}

impl ReactError {
    /// The classified tool failure behind this error, for the result envelope.
    pub fn as_tool_error(&self) -> crate::tool::ToolError {
        match self {
            Self::ToolFailure(error) => error.clone(),
            Self::Timeout(message) => crate::tool::ToolError::Timeout(message.clone()),
            other => crate::tool::ToolError::Failed(other.to_string()),
        }
    }
}

// Explicit impl to route Inner(LlmError) -> Llm variant for better error handling
impl From<ResilienceError<LlmError>> for ReactError {
    fn from(e: ResilienceError<LlmError>) -> Self {
        match e {
            ResilienceError::Inner(llm_err) => ReactError::Llm(llm_err),
            _ => ReactError::Resilience(e),
        }
    }
}

impl From<ResilienceError<()>> for ReactError {
    fn from(e: ResilienceError<()>) -> Self {
        match e {
            ResilienceError::Inner(()) => ReactError::Malformed("Unexpected inner error".into()),
            ResilienceError::RateLimited => ReactError::Resilience(ResilienceError::RateLimited),
            ResilienceError::CircuitOpen => ReactError::Resilience(ResilienceError::CircuitOpen),
        }
    }
}

#[derive(Debug, Error)]
/// Errors raised while building a [`ReActEngine`].
pub enum BuilderError {
    /// No LLM client was supplied.
    #[error("LLM is required")]
    MissingLlm,
}
