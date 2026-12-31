use super::*;

impl<A: ReActApp> ReActEngineBuilder<A> {
    /// Create a builder with sensible defaults.
    pub fn new() -> Self {
        Self {
            llm: None,
            tools: ToolRegistry::new(),
            // No bound by default: a turn ends when the model stops asking
            // for tools, which is the contract the shipped shell relies on.
            max_steps: None,
            safety_budget: crate::safety::ExecutionBudget::default(),
            context_budget: 0,
            // The engine default applies until a host passes its own cap.
            tool_result_cap: TOOL_RESULT_CAP,
            // No per-tool override until a host names one.
            tool_result_caps: std::collections::HashMap::new(),
            tool_spill: None,
            tool_result_sink: None,
            parallel_tool_calls: false,
            telemetry: Telemetry::new(),
            resilience: None,
            llm_timeout_secs: 120,
            // The shipped retry budget: three retries after the first
            // attempt, the same number the engine used before it was a knob.
            max_retries: 3,
            model: String::new(),
            token_counter: TokenCounter::with_default(),
            schema_budget: SchemaBudget::default(),
            react_app: None,
            bus: None,
            agent_name: String::new(),
            decision_hooks: None,
            tools_schema_chars: Arc::new(AtomicUsize::new(0)),
            _phantom: std::marker::PhantomData,
        }
    }

    /// Set the LLM client.
    pub fn llm<S: Send + Sync + Clone + 'static, C: Send + Sync + Clone + 'static>(
        mut self,
        llm: Box<dyn LlmClient<S, C>>,
    ) -> Self
    where
        A: ReActApp<Session = S, Context = C>,
    {
        self.llm = Some(llm);
        self
    }

    /// Register a tool.
    pub fn with_tool(self, t: ToolVariant) -> Self {
        self.tools.register(t);
        self
    }

    /// Set a runaway guard on the number of ReAct steps.
    pub fn max_steps(mut self, steps: usize) -> Self {
        self.max_steps = (steps > 0).then_some(steps);
        self
    }

    /// Set the finite execution budget for one run: model turns, tool calls,
    /// wall time and recovery attempts.
    pub fn execution_budget(mut self, budget: crate::safety::ExecutionBudget) -> Self {
        self.safety_budget = budget;
        self
    }

    /// Set the retry budget for a transient provider failure.
    pub fn max_retries(mut self, retries: u32) -> Self {
        self.max_retries = retries;
        self
    }

    /// Set the send-side token ceiling used for mid-turn compaction.
    pub fn context_budget(mut self, tokens: usize) -> Self {
        self.context_budget = tokens;
        self
    }

    /// Set the most text one tool result may add to the model context.
    pub fn tool_result_cap(mut self, cap: usize) -> Self {
        self.tool_result_cap = if cap == 0 { TOOL_RESULT_CAP } else { cap };
        self
    }

    /// Install a host hook that preserves results cut by the model cap.
    pub fn tool_spill(mut self, spill: Arc<dyn ToolSpill>) -> Self {
        self.tool_spill = Some(spill);
        self
    }

    /// Install a host hook that keeps the full envelope of every result.
    pub fn tool_result_sink(mut self, sink: Arc<dyn ToolResultSink>) -> Self {
        self.tool_result_sink = Some(sink);
        self
    }

    /// Override the result cap for one tool, keyed by the name it registers.
    pub fn tool_result_cap_for(mut self, tool: impl Into<String>, cap: usize) -> Self {
        if cap > 0 {
            self.tool_result_caps.insert(tool.into(), cap);
        }
        self
    }

    /// Apply a map of per-tool overrides; zero entries keep the generic cap.
    pub fn tool_result_caps(mut self, caps: std::collections::HashMap<String, usize>) -> Self {
        for (tool, cap) in caps {
            if cap > 0 {
                self.tool_result_caps.insert(tool, cap);
            }
        }
        self
    }

    /// Set the cumulative tool-schema byte budget for one turn. Zero selects
    /// the engine default; a per-tool limit is set separately.
    pub fn schema_budget(mut self, bytes: usize) -> Self {
        self.schema_budget = SchemaBudget::new(bytes, self.schema_budget.per_tool());
        self
    }

    /// Set the byte ceiling for one revealed tool schema. Zero selects the
    /// engine default.
    pub fn schema_per_tool(mut self, bytes: usize) -> Self {
        self.schema_budget = SchemaBudget::new(self.schema_budget.limit(), bytes);
        self
    }

    /// Run one response's tool calls concurrently instead of one at a time.
    pub fn parallel_tool_calls(mut self, parallel: bool) -> Self {
        self.parallel_tool_calls = parallel;
        self
    }

    /// Set the telemetry sink.
    pub fn telemetry(mut self, telemetry: Telemetry) -> Self {
        self.telemetry = telemetry;
        self
    }

    /// Set the resilience configuration.
    pub fn resilience(mut self, resilience: ReActResilience) -> Self {
        log::debug!(
            "[ReActEngine] Resilience enabled: circuit_state={:?}, rate_limit_remaining={:?}",
            resilience.circuit_state(),
            resilience.rate_limit_remaining()
        );
        self.resilience = Some(resilience);
        self
    }

    /// Set the per-call LLM timeout in seconds.
    pub fn llm_timeout(mut self, secs: u64) -> Self {
        self.llm_timeout_secs = secs;
        self
    }

    /// Set the model name reported in telemetry.
    pub fn model(mut self, model: String) -> Self {
        self.model = model;
        self
    }

    /// Set the app providing the ReAct hooks.
    pub fn app(mut self, app: A) -> Self {
        self.react_app = Some(app);
        self
    }

    /// Set the bus used to publish tool events.
    pub fn bus(mut self, bus: Bus) -> Self {
        self.bus = Some(bus);
        self
    }

    /// Set the agent name used as the bus topic prefix.
    pub fn agent_name(mut self, name: String) -> Self {
        self.agent_name = name;
        self
    }

    /// Install optional decision hooks. Without hooks the engine never
    /// constructs a decision request or touches the decision runtime.
    pub fn decision_hooks(mut self, hooks: Arc<dyn crate::decision::DecisionHooks>) -> Self {
        self.decision_hooks = Some(hooks);
        self
    }

    /// Share the serialized tool-schema byte count of each model request with
    /// the host's context meter.
    pub fn tools_schema_counter(mut self, counter: Arc<AtomicUsize>) -> Self {
        self.tools_schema_chars = counter;
        self
    }
}

impl<A: ReActApp + Default> ReActEngineBuilder<A> {
    /// Build the engine, or fail if no LLM was set.
    pub fn build(self) -> Result<ReActEngine<A>, BuilderError> {
        let llm = self.llm.ok_or(BuilderError::MissingLlm)?;
        let tools = Arc::new(self.tools);
        let bus = self.bus.clone();
        let agent_name = self.agent_name.clone();
        let has_bus = bus.is_some() && !agent_name.is_empty();
        let run_manager = Arc::new(if has_bus {
            ToolRunManager::new().with_bus(bus.unwrap(), agent_name)
        } else {
            ToolRunManager::new()
        });
        let mgr = run_manager.clone();
        let cancel_tools = tools.clone();
        if has_bus {
            run_manager.start_listener(tools.clone());
        }
        tools.register(ToolVariant::Sync(Box::new(FnTool {
            name: "cancel_tool".to_string(),
            description: "Cancel a running tool by its call_id. Pass the exact call_id from the tool call you want to cancel.".to_string(),
            f: Box::new(move |input: &Value| {
                let call_id = input.get("call_id").and_then(|v| v.as_str()).unwrap_or("");
                if let Some(name) = mgr.cancel(call_id) {
                    if let Some(tool) = cancel_tools.get(&name) {
                        tool.cancel(call_id);
                    }
                    serde_json::json!({"status": "cancelled", "call_id": call_id})
                } else {
                    serde_json::json!({"status": "not_found", "call_id": call_id, "message": "No running tool found with this call_id"})
                }
            }),
        })));
        Ok(ReActEngine {
            llm,
            tools,
            max_steps: self.max_steps,
            safety_budget: self.safety_budget,
            diagnostics: Arc::new(std::sync::Mutex::new(None)),
            context_budget: self.context_budget,
            tool_result_cap: self.tool_result_cap,
            tool_result_caps: self.tool_result_caps,
            tool_spill: self.tool_spill,
            tool_result_sink: self.tool_result_sink,
            parallel_tool_calls: self.parallel_tool_calls,
            telemetry: self.telemetry,
            llm_timeout_secs: self.llm_timeout_secs,
            max_retries: self.max_retries,
            model: self.model,
            token_counter: self.token_counter,
            react_app: self.react_app.unwrap_or_default(),
            resilience: self.resilience,
            schema_budget: self.schema_budget,
            tool_call_count: AtomicU64::new(0),
            turn: AtomicU64::new(0),
            tool_time_nanos: AtomicU64::new(0),
            stop_flag: Arc::new(AtomicBool::new(false)),
            run_manager,
            decision_hooks: self.decision_hooks,
            tools_schema_chars: self.tools_schema_chars,
        })
    }
}

impl<A: ReActApp + Default> Default for ReActEngineBuilder<A> {
    fn default() -> Self {
        Self::new()
    }
}
