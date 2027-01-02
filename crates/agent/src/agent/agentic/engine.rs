use super::*;

use crate::agent::context::CompactionOutcome;

/// A React failure that keeps its LLM kind.
fn react_failure(e: react::engine::ReactError) -> AgentError {
    match e {
        react::engine::ReactError::Llm(llm) => AgentError::Llm(llm),
        // A classified tool failure keeps its class (and one label) instead of
        // becoming a generic session sentence.
        react::engine::ReactError::ToolFailure(error) => AgentError::Tool(error),
        other => AgentError::Session(other.to_string()),
    }
}

/// Owns the session history for one run and puts it back when the run ends.
struct SessionRestore<'a> {
    agent: &'a Agent,
    session: Option<AgentSession>,
}

impl<'a> SessionRestore<'a> {
    fn new(agent: &'a Agent, messages: Vec<LlmMessage>) -> Self {
        let mut session = AgentSession::new();
        session.restore_messages(messages);
        Self {
            agent,
            session: Some(session),
        }
    }

    fn session(&self) -> &AgentSession {
        self.session.as_ref().expect("a live restore session")
    }

    fn session_mut(&mut self) -> &mut AgentSession {
        self.session
            .as_mut()
            .expect("session is present until restore runs")
    }

    /// Move the current messages back into the agent's session.
    fn restore(&mut self) {
        if let Some(mut session) = self.session.take() {
            let messages = session.take_messages();
            let mut target = self.agent.session.lock().unwrap();
            target.restore_messages(messages);
        }
    }
}

impl Drop for SessionRestore<'_> {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Whether the hosted web-search tool is offered on this request.
fn offers_web_search(enabled: bool, api_mode: &str) -> bool {
    enabled && api_mode == "responses"
}

/// The engine budget for one run, matching the config's step contract.
///
/// `max_steps == 0` means the caller imposed no step ceiling: the turn ends
/// when the model stops asking for tools. A positive `max_steps` closes the
/// loop with a graceful answer, so the engine's independent model-turn cap
/// must not end the run with an error before that guard fires.
fn execution_budget(config: &AgentConfig) -> react::safety::ExecutionBudget {
    let budget = react::safety::ExecutionBudget::default().with_model_turns(0);
    if config.max_steps == 0 {
        budget
            .with_tool_calls(0)
            .with_wall_time(std::time::Duration::ZERO)
    } else {
        budget
    }
}

/// The smallest foldable span, in estimated tokens, worth a summarizer call.
const COMPACT_MIN_SPAN_TOKENS: usize = 512;

/// Append one prompt section, separated from what is already there.
fn push_paragraph(base: &mut String, text: &str) {
    if text.trim().is_empty() {
        return;
    }
    if !base.is_empty() {
        base.push_str("\n\n");
    }
    base.push_str(text);
}

/// The runtime task key for one agent turn.
const SKILL_TASK: &str = "session";

/// Resolve and compose a model-selected Skill through the task-scoped runtime.
fn compose_skill_load(
    base: &[crate::skills::SkillContent],
    live: &[crate::skills::SkillContent],
    name: &str,
    runtime: &std::sync::Arc<std::sync::Mutex<crate::skills::SkillRuntime>>,
) -> Result<crate::skills::ComposedSkills, String> {
    use crate::skills::{SkillContent, SkillIndex, SkillLoadError, SkillPermission};

    let all: Vec<&SkillContent> = base.iter().chain(live.iter()).collect();
    let index = SkillIndex::from_metadata(all.iter().map(|skill| skill.metadata.clone()));
    let mut runtime = runtime
        .lock()
        .map_err(|_| "skill runtime lock is poisoned".to_string())?;
    runtime.replace_index(index);
    let mut roots = runtime.active(SKILL_TASK);
    roots.push(name.to_string());
    roots.sort();
    roots.dedup();
    let plan = runtime
        .plan(SKILL_TASK, &roots)
        .map_err(|error| error.to_string())?;

    for planned in &plan.order {
        let Some(registered) = all
            .iter()
            .find(|skill| &skill.metadata.name == planned)
            .copied()
        else {
            return Err(format!(
                "the activation plan names '{planned}', but no such skill is registered"
            ));
        };
        let instructions = if registered.metadata.digest.is_empty() {
            registered.instructions.clone()
        } else {
            match runtime.index().load(planned) {
                Ok(loaded) => loaded.instructions,
                Err(SkillLoadError::Stale {
                    expected, actual, ..
                }) => {
                    return Err(format!(
                        "Skill '{planned}' changed after it was indexed (expected digest {expected}, found {actual}); reload the catalogue and try again"
                    ));
                }
                Err(_) => registered.instructions.clone(),
            }
        };
        let body = SkillContent {
            metadata: registered.metadata.clone(),
            instructions,
            skill_dir: registered.skill_dir.clone(),
        };
        runtime
            .activate_with_body(SKILL_TASK, &body, SkillPermission::Model)
            .map_err(|error| error.to_string())?;
    }

    runtime
        .compose(SKILL_TASK)
        .map_err(|error| error.to_string())
}

impl Agent {
    /// Prepare context with tools and skills populated from the agent's state.
    /// Shared by react() and stream() to avoid code duplication.
    pub(super) fn prepare_context(&self) -> AgentReactContext {
        self.prepare_context_for_view(None)
    }

    /// Prepare model context from one immutable request view when present.
    pub(super) fn prepare_context_for_view(
        &self,
        request_view: Option<&crate::agent::contributions::AgentRequestView>,
    ) -> AgentReactContext {
        let mut context = AgentReactContext::new(self.config.name.clone());
        self.fill_model_tools_for_view(&mut context, request_view);

        let skill_search = request_view.map_or_else(
            || self.skill_search(),
            |view| self.skill_search_for_view(view),
        );
        if !skill_search {
            context.skills = request_view.map_or_else(
                || self.model_skills(),
                |view| self.model_skills_for_view(view),
            );
        }

        context
    }

    pub(super) fn fill_model_tools_for_view(
        &self,
        context: &mut AgentReactContext,
        request_view: Option<&crate::agent::contributions::AgentRequestView>,
    ) {
        context.tools = self.advertised_model_tools_for_view(request_view);
    }

    /// The tool definitions the next provider request advertises: the admitted
    /// core/discovered tools, hosted web search when offered, and the skill
    /// search in search mode.
    pub fn advertised_model_tools(&self) -> Vec<react::llm::LlmTool> {
        self.advertised_model_tools_for_view(None)
    }

    fn advertised_model_tools_for_view(
        &self,
        request_view: Option<&crate::agent::contributions::AgentRequestView>,
    ) -> Vec<react::llm::LlmTool> {
        let mut tools = request_view.map_or_else(
            || self.model_tools(),
            |view| self.model_tools_for_view(view),
        );
        let conversation = self.classified_action_intent() == Some(ActionIntent::Unknown);
        if !conversation && offers_web_search(self.config.web_search, &self.config.api_mode) {
            tools.push(react::llm::LlmTool::web_search(None));
        }
        // The tool search is already part of model_tools when anything is
        // withheld; the skill search rides on every search-mode request.
        if !self.skill_catalogue {
            tools.push(super::discovery::find_skill_definition());
        }
        tools.sort_by(|a, b| a.name.cmp(&b.name));
        tools.dedup_by(|a, b| a.name == b.name);
        tools
    }

    /// Build a ReActEngine with the standard adapter stack (LLM, tools, skills).
    /// Request-view engines are always fresh: their Ferris adapters and skill
    /// resolvers are bound to one pinned revision and are never cached.
    fn build_react_engine(&self) -> Result<ReActEngine<AgentReActApp>, AgentError> {
        self.build_react_engine_for_view(None)
    }

    fn build_react_engine_for_view(
        &self,
        request_view: Option<&crate::agent::contributions::AgentRequestView>,
    ) -> Result<ReActEngine<AgentReActApp>, AgentError> {
        let request_live_tools = if let Some(view) = request_view {
            let mut tools = view.legacy_tools().cloned().unwrap_or_else(|| {
                self.live_tools
                    .read()
                    .map(|live| live.clone())
                    .unwrap_or_else(|_| ToolRegistry::new())
            });
            for contribution in view.snapshot().tools() {
                let name = contribution.name();
                if self.registry.as_deref().is_some_and(|registry| {
                    registry.get(name).is_some() || registry.get_async(name).is_some()
                }) {
                    return Err(AgentError::Session(format!(
                        "Ferris tool '{name}' collides with a base Agent tool"
                    )));
                }
                tools
                    .register_async(Arc::clone(contribution.dispatch()))
                    .map_err(|error| {
                        AgentError::Session(format!(
                            "could not bind Ferris tool '{name}' to request revision {}: {error}",
                            view.snapshot().revision().get()
                        ))
                    })?;
            }
            Arc::new(std::sync::RwLock::new(tools))
        } else {
            Arc::clone(&self.live_tools)
        };
        let request_live_skills = if let Some(view) = request_view {
            let mut skills = view.legacy_skills().map_or_else(
                || {
                    self.live_skills
                        .read()
                        .map(|live| live.clone())
                        .unwrap_or_default()
                },
                |skills| skills.to_vec(),
            );
            skills.extend(view.snapshot().skills().iter().cloned());
            Arc::new(std::sync::RwLock::new(skills))
        } else {
            Arc::clone(&self.live_skills)
        };
        let skill_search = request_view.map_or_else(
            || self.skill_search(),
            |view| self.skill_search_for_view(view),
        );
        let model_skills = request_view.map_or_else(
            || self.model_skills(),
            |view| self.model_skills_for_view(view),
        );
        let request_admission = request_view.map(|view| self.tool_admission_for_view(view));
        let request_schema_withheld = request_admission.as_ref().map_or_else(
            || Arc::clone(&self.schema_withheld),
            |admission| Arc::new(std::sync::RwLock::new(admission.withheld_set())),
        );
        let request_registry_view = if request_view.is_some() {
            Arc::new(std::sync::RwLock::new(
                self.registry_view
                    .read()
                    .map(|view| view.clone())
                    .unwrap_or(None),
            ))
        } else {
            Arc::clone(&self.registry_view)
        };
        let has_deferred_tools = request_view.map_or_else(
            || self.has_deferred_tools(),
            |view| {
                self.initial_tool_scope.is_some()
                    || !self.policy_withheld_names_for_view(view).is_empty()
                    || request_admission
                        .as_ref()
                        .is_some_and(|admission| admission.has_withheld())
                    || view
                        .snapshot()
                        .tools()
                        .iter()
                        .any(|tool| self.is_deferred_tool(tool.name()))
            },
        );
        let react_llm = self.llm.clone().as_dyn();

        let app = AgentReActApp::new(
            Arc::new(self.hooks.clone()),
            Arc::new(self.plugins.clone()),
            self.config.name.clone(),
        )
        .with_steers(self.steers.clone())
        // Issue #466: the generation-policy round runs on the app's
        // `before_llm_call` seam, in the mode the agent currently holds.
        .with_generation_policy(Arc::clone(&self.generation_policy));

        let llm_timeout = if self.config.timeout_secs == 0 {
            react::llm::vendor::DEFAULT_READ_TIMEOUT.as_secs()
        } else {
            self.config.timeout_secs
        };
        let mut builder = ReActEngineBuilder::<AgentReActApp>::new()
            .llm(react_llm)
            .tools_schema_counter(Arc::clone(&self.last_tools_schema_chars))
            .resilience(self.resilience.clone())
            .llm_timeout(llm_timeout)
            .max_retries(self.config.max_retries)
            .parallel_tool_calls(self.config.parallel_tool_calls)
            .context_budget(self.context_budget)
            .schema_budget(self.tool_schema_budget)
            .tool_result_cap(self.config.tool_output_cap)
            // A tool whose own paging bounds it keeps that bound; every other
            // tool keeps the generic cap.
            .tool_result_caps(self.tool_output_caps.clone())
            .model(self.config.model.clone())
            .app(app);
        if let Some(spill) = &self.tool_spill {
            builder = builder.tool_spill(spill.clone());
        }
        if let Some(sink) = &self.tool_result_sink {
            builder = builder.tool_result_sink(sink.clone());
        }
        builder = builder.execution_budget(execution_budget(&self.config));
        if self.config.max_steps > 0 {
            builder = builder.max_steps(self.config.max_steps);
        }

        if let Some(ref bus) = self.bus {
            builder = builder
                .bus(bus.clone())
                .agent_name(self.config.name.clone());
        }
        if let Some(hooks) = self.decision_hooks.as_ref() {
            builder = builder.decision_hooks(hooks.clone());
        }

        if let Some(ref registry) = self.registry {
            for (_name, tool) in registry.iter() {
                let tool_adapter = Box::new(ExtensibleToolAdapter::new(
                    tool.clone(),
                    self.plugins.clone(),
                    self.hooks.clone(),
                    self.config.name.clone(),
                ));
                builder = builder.with_tool(ToolVariant::Sync(tool_adapter));
            }

            // Handle async tools (like MCP tools) that implement AsyncTool
            for name in registry.async_tool_names() {
                if let Some(async_tool) = registry.get_async(&name) {
                    let tool_adapter = Box::new(AsyncExtensibleToolAdapter::new(async_tool));
                    builder = builder.with_tool(ToolVariant::Async(tool_adapter));
                }
            }
        }

        if let Ok(live) = request_live_tools.read() {
            let build_owns = |name: &str| {
                self.registry.as_deref().is_some_and(|registry| {
                    registry.get(name).is_some() || registry.get_async(name).is_some()
                })
            };
            for (name, tool) in live.iter() {
                if build_owns(name) {
                    continue;
                }
                let tool_adapter = Box::new(ExtensibleToolAdapter::new(
                    tool.clone(),
                    self.plugins.clone(),
                    self.hooks.clone(),
                    self.config.name.clone(),
                ));
                builder = builder.with_tool(ToolVariant::Sync(tool_adapter));
            }
            for name in live.list() {
                if build_owns(&name) {
                    continue;
                }
                if let Some(async_tool) = live.get_async(&name) {
                    let tool_adapter = Box::new(AsyncExtensibleToolAdapter::new(async_tool));
                    builder = builder.with_tool(ToolVariant::Async(tool_adapter));
                }
            }
        }

        if has_deferred_tools {
            let withheld = super::discovery::Withheld::new(
                self.deferred_tools.clone(),
                self.deferred_prefixes.clone(),
            )
            .with_budget(Arc::clone(&request_schema_withheld));
            let find = super::discovery::find_tool(
                self.registry.clone(),
                Arc::clone(&request_live_tools),
                Arc::clone(&request_registry_view),
                withheld,
            );
            builder = builder.with_tool(ToolVariant::Sync(Box::new(ExtensibleToolAdapter::new(
                Arc::new(find),
                self.plugins.clone(),
                self.hooks.clone(),
                self.config.name.clone(),
            ))));
        }

        if skill_search {
            let search =
                super::discovery::find_skill(self.skills.clone(), Arc::clone(&request_live_skills));
            builder = builder.with_tool(ToolVariant::Sync(Box::new(ExtensibleToolAdapter::new(
                Arc::new(search),
                self.plugins.clone(),
                self.hooks.clone(),
                self.config.name.clone(),
            ))));
        }

        if !model_skills.is_empty() {
            let load_skill_tool = Arc::new(FunctionTool::new(
                "load_skill",
                "Load a skill by name to get its instructions",
                serde_json::json!({
                    "type": "object",
                    "properties": {
                        "name": {
                            "type": "string",
                            "description": "Name of the skill to load"
                        }
                    },
                    "required": ["name"]
                }),
                {
                    let base = self.skills.clone();
                    let live = Arc::clone(&request_live_skills);
                    let runtime = Arc::clone(&self.skill_runtime);
                    let tune_slot = Arc::clone(&self.loaded_skill_tune);
                    let policy = Arc::clone(&self.generation_policy);
                    move |args: &serde_json::Value| {
                        let name = args
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("unknown");
                        let live = live.read().ok();
                        let live = live.as_deref().map(Vec::as_slice).unwrap_or(&[]);
                        match crate::skills::lookup_for_model_in(&base, live, name) {
                            crate::skills::ModelSkillLookup::Found(skill) => {
                                let composed = match compose_skill_load(&base, live, name, &runtime)
                                {
                                    Ok(composed) => composed,
                                    Err(error) => {
                                        return Ok(serde_json::json!({ "error": error }));
                                    }
                                };
                                let loaded: Vec<&crate::skills::SkillContent> = composed
                                    .skills
                                    .iter()
                                    .filter_map(|name| {
                                        base.iter()
                                            .chain(live.iter())
                                            .find(|skill| &skill.metadata.name == name)
                                    })
                                    .collect();
                                super::record_loaded_tune(&tune_slot, &policy, &loaded);
                                Ok(serde_json::json!({
                                    "name": skill.metadata.name,
                                    "description": skill.metadata.description,
                                    "instructions": composed.text,
                                    "skills": composed.skills,
                                    "instruction_bytes": composed.bytes,
                                    "deduplicated": composed.deduplicated,
                                    "skill_dir": skill.skill_dir.to_string_lossy(),
                                    "version": skill.metadata.version.display(),
                                    "category": skill.metadata.category.as_str(),
                                    "tags": skill.metadata.tags,
                                    "source": skill.metadata.source.as_str(),
                                    "publisher": skill.metadata.publisher,
                                    "digest": skill.metadata.digest,
                                }))
                            }
                            // The reference's refusal, verbatim in shape: the name
                            // exists, the model may not open it.
                            crate::skills::ModelSkillLookup::UserOnly(_) => Ok(serde_json::json!({
                                "error": format!("Skill '{name}' is not available for model invocation")
                            })),
                            crate::skills::ModelSkillLookup::Unknown => {
                                let suggestions =
                                    super::discovery::suggested_skill_names(&base, live, name);
                                Ok(serde_json::json!({
                                    "error": format!("Skill '{}' not found. Use find_skill to search by purpose.", name),
                                    "suggested_names": suggestions
                                }))
                            }
                        }
                    }
                },
            ));
            builder = builder.with_tool(ToolVariant::Sync(Box::new(ExtensibleToolAdapter::new(
                load_skill_tool,
                self.plugins.clone(),
                self.hooks.clone(),
                self.config.name.clone(),
            ))));
        }

        builder
            .build()
            .map_err(|e| AgentError::Session(format!("ReAct build error: {}", e)))
    }

    /// Compose the system prompt for a run, appending recalled memories.
    async fn assemble_for(
        &self,
        task: &Content,
        tools: &[react::llm::LlmTool],
        request_view: Option<&crate::agent::contributions::AgentRequestView>,
    ) -> PromptAssembly {
        // The cache identity includes the host-supplied contribution revision;
        // a concurrent publication cannot reuse another turn's prompt.
        let task_key = task.retrieval_text().unwrap_or_default();
        let revision = request_view.map(|view| view.snapshot().revision());
        let request_id = request_view.map(|view| view.request_id());
        if let Ok(cache) = self.system_prompt_cache.lock()
            && let Some((key, cached_revision, cached_request_id, assembly)) = cache.as_ref()
            && *key == task_key
            && *cached_revision == revision
            && *cached_request_id == request_id
        {
            return assembly.clone();
        }
        let discovery = super::discovery::prompt_block(tools);
        let standing = &self.config.system_prompt;
        let mut base = match standing.strip_prefix(crate::agent::prompts::HARNESS_IDENTITY) {
            Some(rest) => {
                let mut opened = String::from(crate::agent::prompts::HARNESS_IDENTITY);
                push_paragraph(&mut opened, &discovery);
                push_paragraph(&mut opened, rest.trim_start());
                opened
            }
            None => {
                let mut opened = String::new();
                push_paragraph(&mut opened, &discovery);
                push_paragraph(&mut opened, standing);
                opened
            }
        };
        if let Some(view) = request_view {
            if let Some(prompts) = view.legacy_prompts() {
                for prompt in prompts {
                    push_paragraph(&mut base, prompt);
                }
            } else if let Ok(prompts) = self.live_prompts.read() {
                for prompt in prompts.iter() {
                    push_paragraph(&mut base, prompt);
                }
            }
            for prompt in view.snapshot().prompt_fragments() {
                push_paragraph(&mut base, prompt);
            }
        } else if let Ok(prompts) = self.live_prompts.read() {
            for prompt in prompts.iter() {
                push_paragraph(&mut base, prompt);
            }
        }
        let memory = match task.retrieval_text() {
            Some(query) => self.recall_report(&query).await,
            None => {
                log::debug!("memory retrieval skipped: no usable text query in this turn");
                crate::agent::agentic::MemoryRecallReport {
                    skip: Some("no usable text query in this turn".to_string()),
                    ..Default::default()
                }
            }
        };
        let result = react::template::with_memory(&base, None);
        let assembly = PromptAssembly {
            system_prompt: result,
            base_prompt: base,
            memory,
        };
        if let Ok(mut cache) = self.system_prompt_cache.lock() {
            *cache = Some((task_key, revision, request_id, assembly.clone()));
        }
        assembly
    }

    /// The stable system prompt a turn for `task` will carry: the discovery
    /// block, the configured persona and any live prompt sections. Retrieved
    /// memory is deliberately absent; [`Self::assemble_prompt`] returns it in
    /// `memory.block` for the separate untrusted context channel (issues
    /// #439/#440).
    pub async fn injected_system_prompt(&self, task: &Content) -> String {
        self.assemble_prompt(task).await.system_prompt
    }

    /// The full typed assembly a turn for `task` will carry (issue #346):
    /// the exact system prompt plus the memory recall account. Hosts derive
    /// diagnostics from this snapshot, not from searching the rendered text.
    pub async fn assemble_prompt(&self, task: &Content) -> PromptAssembly {
        // A fresh assembly for this turn: drop any prior turn's cached prompt.
        if let Ok(mut cache) = self.system_prompt_cache.lock() {
            *cache = None;
        }
        let context = self.prepare_context();
        self.assemble_for(task, context.tools.as_slice(), None)
            .await
    }

    /// Assemble the prompt from the same request-pinned contribution revision
    /// that will be used by the stream and every tool dispatch in the turn.
    pub async fn assemble_prompt_for_view(
        &self,
        task: &Content,
        view: &crate::agent::contributions::AgentRequestView,
    ) -> PromptAssembly {
        if let Ok(mut cache) = self.system_prompt_cache.lock() {
            *cache = None;
        }
        let context = self.prepare_context_for_view(Some(view));
        self.assemble_for(task, context.tools.as_slice(), Some(view))
            .await
    }

    /// Run the agent using ReAct engine. Uses the agent's existing session
    /// and writes results back after completion. Session is not locked during
    /// engine execution to avoid deadlocks with hooks.
    pub async fn react(&self, task: impl Into<Content>) -> Result<String, AgentError> {
        self.reset_skill_runtime();
        let request_view = self
            .begin_request_view()
            .map_err(|error| AgentError::Session(error.to_string()))?;
        let task_content = task.into();
        let wall_start = std::time::Instant::now();
        let turn_start = crate::agent::TurnStartWrapper::new(
            self.config.name.clone(),
            task_content.as_text().unwrap_or_default(),
        );
        if self.plugins.on_turn_start(turn_start).await.is_none() {
            return Ok("turn aborted by plugin".to_string());
        }

        let (mut engine, mut context) = if let Some(view) = request_view.as_ref() {
            (
                Some(self.build_react_engine_for_view(Some(view))?),
                Some(self.prepare_context_for_view(Some(view))),
            )
        } else {
            let mut engine_cache = self.engine_cache.lock().unwrap();
            let mut context_cache = self.context_cache.lock().unwrap();
            if engine_cache.is_none() || context_cache.is_none() {
                drop(engine_cache);
                drop(context_cache);
                let eng = self.build_react_engine()?;
                let ctx = self.prepare_context();
                let mut ec = self.engine_cache.lock().unwrap();
                let mut cc = self.context_cache.lock().unwrap();
                *ec = Some(eng);
                *cc = Some(ctx);
                (Some(ec.take().unwrap()), Some(cc.take().unwrap()))
            } else {
                (
                    Some(engine_cache.take().unwrap()),
                    Some(context_cache.take().unwrap()),
                )
            }
        };

        if let Some(context) = context.as_mut() {
            self.fill_model_tools_for_view(context, request_view.as_ref());
        }

        // A cached engine's counters span its whole lifetime; snapshot them
        // before the run so metrics record only what this run added.
        let (pre_prompt_tokens, pre_completion_tokens) = engine
            .as_ref()
            .map(|e| e.cumulative_token_usage())
            .unwrap_or((0, 0));
        let pre_tool_calls = engine.as_ref().map(|e| e.tool_call_count()).unwrap_or(0);
        let pre_tool_time = engine
            .as_ref()
            .map(|e| e.tool_time())
            .unwrap_or(std::time::Duration::ZERO);

        let messages = {
            let mut session = self.session.lock().unwrap();
            session.take_messages()
        };
        let mut session_restore = SessionRestore::new(self, messages);
        let tools = context
            .as_ref()
            .expect("a prepared context for this run")
            .tools
            .clone();
        let assembled = self
            .assemble_for(&task_content, &tools, request_view.as_ref())
            .await;
        let system_prompt = assembled.system_prompt.clone();
        // system_prompt_for can add a discovery tool (load_skill); snapshot the
        // FINAL array so the typed request and adapter see the same set (#427).
        let tools = context
            .as_ref()
            .expect("a prepared context for this run")
            .tools
            .clone();
        let prompt_text = task_content.as_text().unwrap_or_default().to_string();

        // Snapshot the exact live history BEFORE it is moved into the
        // request; the descriptor and the wire request must agree (issue #427).
        let provider_request = self.describe_provider_request(
            &system_prompt,
            &tools,
            session_restore.session().messages(),
            &task_content,
            Some(&assembled.memory),
        );
        let request = match &provider_request {
            Some(typed) => LlmRequest {
                model: typed.model.clone(),
                input: typed.input.clone(),
                temperature: typed.temperature,
                max_tokens: typed.max_tokens,
                reasoning_effort: typed.reasoning_effort,
                api_mode: typed.api_mode,
                intent: self.action_intent(),
                provider_request: Some(typed.clone()),
                context_blocks: typed.context_blocks.clone(),
                ..Default::default()
            },
            None => {
                let sampling = self.sampling();
                LlmRequest {
                    model: self.config.model.clone(),
                    input: task_content,
                    temperature: Some(sampling.temperature),
                    max_tokens: sampling.max_tokens,
                    reasoning_effort: sampling
                        .reasoning_effort
                        .as_deref()
                        .map(react::llm::ReasoningEffort::from_name),
                    api_mode: react::llm::ApiMode::from_name(&sampling.api_mode),
                    intent: self.action_intent(),
                    ..Default::default()
                }
            }
        };

        // The adapters must serialize the SAME tool definitions the typed
        // request describes, not an independently rebuilt set (issue #427).
        if let (Some(typed), Some(context)) = (&provider_request, context.as_mut()) {
            context.tools = typed.tools.clone();
        }

        let engine_start = std::time::Instant::now();
        let result = engine
            .as_mut()
            .unwrap()
            .react(
                Some(system_prompt),
                request,
                session_restore.session_mut(),
                &mut *context.as_mut().unwrap(),
            )
            .await;
        let engine_time = engine_start.elapsed();

        session_restore.restore();

        match result {
            Ok(answer) => {
                let cumulative_tokens = engine
                    .as_ref()
                    .map(|e| e.cumulative_token_usage())
                    .unwrap_or((0, 0));
                let tool_calls = engine.as_ref().map(|e| e.tool_call_count()).unwrap_or(0);
                let tool_time = engine
                    .as_ref()
                    .map(|e| e.tool_time())
                    .unwrap_or(std::time::Duration::ZERO);
                if request_view.is_none() {
                    let mut ec = self.engine_cache.lock().unwrap();
                    *ec = engine.take();
                    let mut cc = self.context_cache.lock().unwrap();
                    *cc = context.take();
                }
                let wall_time = wall_start.elapsed();
                // Counters on a cached engine accumulate; record this run's delta.
                let input_delta = cumulative_tokens.0.saturating_sub(pre_prompt_tokens);
                let output_delta = cumulative_tokens.1.saturating_sub(pre_completion_tokens);
                self.metrics.record_call(
                    wall_time,
                    engine_time,
                    std::time::Duration::ZERO,
                    input_delta,
                    output_delta,
                );
                let tool_calls_delta = tool_calls.saturating_sub(pre_tool_calls);
                let tool_time_delta = tool_time
                    .checked_sub(pre_tool_time)
                    .unwrap_or(std::time::Duration::ZERO);
                if tool_calls_delta > 0 || tool_time_delta > std::time::Duration::ZERO {
                    self.metrics
                        .record_tool_calls(tool_calls_delta, tool_time_delta);
                }
                self.hooks
                    .trigger_all(HookEvent::OnMessage, HookContext::new(&self.config.name))
                    .await;
                let mut ctx = HookContext::new(&self.config.name);
                ctx.set("total_tokens", (input_delta + output_delta).to_string());
                self.hooks.trigger_all(HookEvent::OnComplete, ctx).await;
                self.remember_exchange(&prompt_text, &answer).await;
                let _ = self
                    .plugins
                    .on_turn_end(crate::agent::TurnEndWrapper {
                        agent: self.config.name.clone(),
                        output: Some(answer.clone()),
                        error: None,
                    })
                    .await;
                Ok(answer)
            }
            Err(e) => {
                drop(engine);
                drop(context);
                if matches!(e, react::engine::ReactError::HookAbort(ref msg) if msg == "Execution stopped by user")
                {
                    let partial = {
                        let session = self.session.lock().unwrap();
                        session
                            .messages()
                            .iter()
                            .rev()
                            .filter_map(|m| match m {
                                LlmMessage::Assistant { content } => Some(content.clone()),
                                LlmMessage::AssistantToolCall { args, .. } => {
                                    Some(serde_json::to_string(args).unwrap_or_default())
                                }
                                _ => None,
                            })
                            .next()
                            .unwrap_or_default()
                    };
                    return Ok(partial);
                }
                self.metrics.record_llm_error();
                let mut ctx = HookContext::new(&self.config.name);
                ctx.set("error", e.to_string());
                let decision = self.hooks.trigger(HookEvent::OnError, ctx).await;
                match decision {
                    HookDecision::Error(msg) => log::warn!("OnError hook error: {}", msg),
                    HookDecision::Abort => return Ok("LLM call aborted by hook".to_string()),
                    HookDecision::Continue => {}
                }
                let _ = self
                    .plugins
                    .on_turn_end(crate::agent::TurnEndWrapper {
                        agent: self.config.name.clone(),
                        output: None,
                        error: Some(e.to_string()),
                    })
                    .await;
                Err(react_failure(e))
            }
        }
    }

    /// Run the agent (delegates to react with session + hooks via AgentReActApp).
    pub async fn run_simple(&self, task: impl Into<Content>) -> Result<String, AgentError> {
        self.react(task).await
    }

    /// Drop the previous turn's Skill activations and composed context.
    fn reset_skill_runtime(&self) {
        if let Ok(mut memo) = self.aged_tools.lock() {
            *memo = None;
        }
        if let Ok(mut runtime) = self.skill_runtime.lock() {
            runtime.finish(SKILL_TASK);
        }
        // The skills the previous run opened tuned that run only: a fresh run
        // starts from the build's sampling and whatever the send applied.
        if let Ok(mut slot) = self.loaded_skill_tune.lock() {
            *slot = crate::agent::tune::ModelTune::default();
        }
        if let Ok(mut cache) = self.context_cache.lock()
            && let Some(context) = cache.as_mut()
        {
            context.clear_skill_instructions();
        }
    }

    /// Condense the session's older history into a model-written checkpoint.
    pub async fn compact_now(
        &self,
        retain_tokens: usize,
        signal: &std::sync::atomic::AtomicBool,
    ) -> Result<Option<CompactionOutcome>, AgentError> {
        use std::sync::atomic::Ordering;

        // Selection first, before any request: nothing safe to fold means no
        // model call at all.
        let (span, before_tokens) = {
            let session = self.session.lock().unwrap();
            let Some((removed, _)) = session.split_for_compaction_at(retain_tokens) else {
                return Ok(None);
            };
            let priced: usize = removed
                .iter()
                .map(crate::agent::context::estimate_message_tokens)
                .sum();
            (removed, priced)
        };
        if before_tokens < COMPACT_MIN_SPAN_TOKENS {
            log::debug!(
                "compaction skipped: foldable span {before_tokens} tokens is under the {COMPACT_MIN_SPAN_TOKENS} floor"
            );
            return Ok(None);
        }

        let instruction_tokens =
            crate::agent::context::estimate_tokens(crate::agent::context::COMPACTION_INSTRUCTION);
        let system_tokens = crate::agent::context::estimate_tokens(&self.config.system_prompt);
        let request_budget = self.config.compaction_input_tokens;
        let overhead = instruction_tokens + system_tokens + 64;
        let digest_budget = if request_budget == 0 {
            0
        } else {
            request_budget.saturating_sub(overhead)
        };
        let digest = crate::agent::context::render_compaction_digest(&span, digest_budget);
        let prompt = format!(
            "{digest}\n\n---\n\n{}",
            crate::agent::context::COMPACTION_INSTRUCTION
        );

        if signal.load(Ordering::SeqCst) {
            return Err(AgentError::Stopped);
        }

        let summary_cap = self
            .config
            .max_tokens
            .filter(|cap| *cap > 0)
            .map_or(crate::agent::context::COMPACTION_MAX_OUTPUT_TOKENS, |cap| {
                cap.min(crate::agent::context::COMPACTION_MAX_OUTPUT_TOKENS)
            });
        let input = Content::Text(prompt);
        let provider_request = self.auxiliary_provider_request(
            input.clone(),
            self.config.system_prompt.clone(),
            Some(summary_cap),
            0.0,
        );
        let request = LlmRequest {
            model: self.config.model.clone(),
            input,
            temperature: Some(0.0),
            max_tokens: Some(summary_cap),
            reasoning_effort: self
                .config
                .reasoning_effort
                .as_deref()
                .map(react::llm::ReasoningEffort::from_name),
            api_mode: react::llm::ApiMode::from_name(&self.config.api_mode),
            provider_request: Some(provider_request),
            ..Default::default()
        };

        let response = self
            .llm
            .complete(
                Some(self.config.system_prompt.clone()),
                request,
                &mut AgentSession::new(),
                &mut self.prepare_context(),
            )
            .await
            .map_err(|err| {
                // The row names the cause; the log keeps the full provider text
                // for the attempt the old generic sentence said was recorded.
                log::warn!("compaction summarizer request failed: {err}");
                AgentError::Compaction(crate::agent::context::CompactionFailure::from_llm_error(
                    &err,
                ))
            })?;

        if signal.load(Ordering::SeqCst) {
            return Err(AgentError::Stopped);
        }

        let summary = crate::agent::context::response_text(&response);
        if summary.trim().is_empty() {
            log::warn!("compaction summarizer returned an empty summary");
            return Err(AgentError::Compaction(
                crate::agent::context::CompactionFailure::EmptySummary,
            ));
        }
        let installed = match crate::agent::context::render_carried_requests(&span) {
            Some(requests) => format!("{requests}\n\n{summary}"),
            None => summary.clone(),
        };

        let framed = crate::agent::context::render_checkpoint(&installed);
        let framed_tokens = crate::agent::context::estimate_message_tokens(&LlmMessage::User {
            content: Content::Text(framed),
        });
        if framed_tokens >= before_tokens {
            log::warn!(
                "compaction summary would not shrink the context: {framed_tokens} >= {before_tokens}"
            );
            return Err(AgentError::Compaction(
                crate::agent::context::CompactionFailure::NotSmaller {
                    framed_tokens,
                    span_tokens: before_tokens,
                },
            ));
        }

        // Validate the exact checkpoint that will be installed. `installed` includes
        // the deterministic verbatim carried-request block; validating only the
        // model-written `summary` rejects facts that are already preserved there.
        if let Err(reason) = crate::agent::context::validate_checkpoint(&installed, &span) {
            log::warn!("compaction checkpoint rejected by the semantic gate: {reason}");
            let failure = if reason.starts_with("cannot prove semantic equivalence") {
                crate::agent::context::CompactionFailure::InconclusiveCheckpoint { reason }
            } else {
                crate::agent::context::CompactionFailure::IncompleteCheckpoint { reason }
            };
            return Err(AgentError::Compaction(failure));
        }

        // Install only now: a failed or cancelled request must leave the
        // session exactly as it was.
        let after_tokens;
        let replaced;
        let checkpoint;
        {
            let mut session = self.session.lock().unwrap();
            replaced = session.install_priced_checkpoint_with(
                retain_tokens,
                &installed,
                Some(self.config.model.clone()),
            );
            checkpoint = session.checkpoints().last().cloned();
            after_tokens = session
                .messages()
                .iter()
                .map(crate::agent::context::estimate_message_tokens)
                .sum();
        }
        if replaced == 0 {
            return Ok(None);
        }
        Ok(Some(crate::agent::context::CompactionOutcome {
            replaced,
            before_tokens,
            after_tokens,
            summary: installed,
            checkpoint,
        }))
    }

    /// Stream the agent response using ReAct-style loop.
    /// Supports tools and skills with multi-turn LLM calls - executes tools and continues
    /// until final response from LLM.
    pub fn stream(
        &self,
        task: impl Into<Content>,
    ) -> Pin<Box<dyn Stream<Item = Result<StreamToken, AgentError>> + Send + '_>> {
        let request_view = match self.begin_request_view() {
            Ok(view) => view,
            Err(error) => {
                return Box::pin(async_stream::stream! {
                    yield Err(AgentError::Session(error.to_string()));
                });
            }
        };
        self.stream_with_optional_view(task, request_view)
    }

    /// Stream one logical turn against a host-pinned contribution revision.
    /// The request view is held by the returned stream until it is completed or dropped.
    pub fn stream_with_view(
        &self,
        task: impl Into<Content>,
        request_view: Option<crate::agent::contributions::AgentRequestView>,
    ) -> Pin<Box<dyn Stream<Item = Result<StreamToken, AgentError>> + Send + '_>> {
        self.stream_with_optional_view(task, request_view)
    }

    fn stream_with_optional_view(
        &self,
        task: impl Into<Content>,
        request_view: Option<crate::agent::contributions::AgentRequestView>,
    ) -> Pin<Box<dyn Stream<Item = Result<StreamToken, AgentError>> + Send + '_>> {
        let task_content = task.into();
        self.reset_skill_runtime();

        let engine = if let Some(view) = request_view.as_ref() {
            match self.build_react_engine_for_view(Some(view)) {
                Ok(engine) => engine,
                Err(error) => {
                    return Box::pin(async_stream::stream! {
                        yield Err(error);
                    });
                }
            }
        } else {
            let cached_engine = {
                let mut cache = self.engine_cache.lock().unwrap();
                cache.take()
            };
            match cached_engine {
                Some(engine) => engine,
                None => match self.build_react_engine() {
                    Ok(engine) => engine,
                    Err(error) => {
                        return Box::pin(async_stream::stream! {
                            yield Err(error);
                        });
                    }
                },
            }
        };

        let mut context = if let Some(view) = request_view.as_ref() {
            self.prepare_context_for_view(Some(view))
        } else {
            let cached_context = {
                let mut cache = self.context_cache.lock().unwrap();
                cache.take()
            };
            match cached_context {
                Some(context) => context,
                None => self.prepare_context(),
            }
        };
        // Refresh the array for THIS turn's intent: the cached context may come
        // from a turn with a different scope (issue #435).
        self.fill_model_tools_for_view(&mut context, request_view.as_ref());

        // Snapshot engine counters before the run so the values stored for
        // this stream describe this run, not the engine's whole lifetime.
        let (pre_prompt_tokens, pre_completion_tokens) = engine.cumulative_token_usage();
        let pre_cached_tokens = engine.cumulative_cached_tokens();
        let pre_tool_calls = engine.tool_call_count();
        let pre_tool_time = engine.tool_time();

        let messages = {
            let mut session = self.session.lock().unwrap();
            session.take_messages()
        };
        let session_restore = SessionRestore::new(self, messages);

        let stream = async_stream::stream! {
            let mut engine = engine;
            let mut context = context;
            let mut session_restore = session_restore;
            let mut reply = String::new();

            // Reset the per-stream readings first: a run that aborts early
            // must not replay the previous stream's values.
            {
                let mut ts = self.last_stream_tokens.lock().unwrap();
                *ts = Some((0, 0));
                let mut cs = self.last_stream_cache_tokens.lock().unwrap();
                *cs = Some(0);
                let mut tc = self.last_stream_tool_calls.lock().unwrap();
                *tc = 0;
                let mut tt = self.last_stream_tool_time.lock().unwrap();
                *tt = std::time::Duration::ZERO;
            }

            let assembled = self
                .assemble_for(&task_content, context.tools.as_slice(), request_view.as_ref())
                .await;
            let system_prompt = assembled.system_prompt.clone();
            let prompt_text = task_content.as_text().unwrap_or_default().to_string();
            let provider_request = self.describe_provider_request(
                &system_prompt,
                context.tools.as_slice(),
                session_restore.session().messages(),
                &task_content,
                Some(&assembled.memory),
            );
            if let Some(typed) = &provider_request {
                context.tools = typed.tools.clone();
            }
            let request = match &provider_request {
                Some(typed) => LlmRequest {
                    model: typed.model.clone(),
                    input: typed.input.clone(),
                    temperature: typed.temperature,
                    max_tokens: typed.max_tokens,
                    reasoning_effort: typed.reasoning_effort,
                    api_mode: typed.api_mode,
                    intent: self.action_intent(),
                    provider_request: Some(typed.clone()),
                    context_blocks: typed.context_blocks.clone(),
                    ..Default::default()
                },
                None => {
                    let sampling = self.sampling();
                    LlmRequest {
                        model: self.config.model.clone(),
                        input: task_content,
                        temperature: Some(sampling.temperature),
                        max_tokens: sampling.max_tokens,
                        reasoning_effort: sampling
                            .reasoning_effort
                            .as_deref()
                            .map(react::llm::ReasoningEffort::from_name),
                        api_mode: react::llm::ApiMode::from_name(&sampling.api_mode),
                        intent: self.action_intent(),
                        ..Default::default()
                    }
                }
            };

            let mut terminal_token: Option<StreamToken> = None;
            {
                let react_stream =
                    engine.react_stream(Some(system_prompt), request, session_restore.session_mut(), &mut context);
                futures::pin_mut!(react_stream);
                let plugin_list = self.plugins.plugins();
                let hooks = self.hooks.clone();
                let agent_name = self.config.name.clone();

                while let Some(item) = react_stream.next().await {
                    match item {
                        Ok(token) if matches!(token, StreamToken::Done | StreamToken::Stopped) => {
                            terminal_token = Some(token);
                            break;
                        }
                        Ok(token) => {
                            // Snapshot the plugins once per stream and move the
                            // token into the wrapper: this runs for every chunk.
                            let final_token = if plugin_list.is_empty() {
                                token
                            } else {
                                let wrapped = StreamTokenWrapper::from_token(token);
                                match PluginRegistry::on_stream_token_with(&plugin_list, wrapped)
                                    .await
                                {
                                    Some(modified) => modified.into_token(),
                                    None => continue,
                                }
                            };
                            if let StreamToken::Text(text) = &final_token {
                                reply.push_str(text);
                            }
                            yield Ok(final_token);
                        }
                        Err(e) => {
                            let mut ctx = HookContext::new(&agent_name);
                            ctx.set("error", e.to_string());
                            let decision = hooks.trigger(HookEvent::OnError, ctx).await;
                            match decision {
                                HookDecision::Error(msg) => log::warn!("OnError hook error: {}", msg),
                                HookDecision::Abort => {
                                    yield Ok(StreamToken::Done);
                                    return;
                                }
                                HookDecision::Continue => {}
                            }
                            yield Err(react_failure(e));
                        }
                    }
                }
            }

            // Remember the exchange only after the run completed cleanly: an
            // aborted stream returns from inside the loop above.
            self.remember_exchange(&prompt_text, &reply).await;

            session_restore.restore();

            {
                let cumulative = engine.cumulative_token_usage();
                let tokens = (
                    cumulative.0.saturating_sub(pre_prompt_tokens),
                    cumulative.1.saturating_sub(pre_completion_tokens),
                );
                let tool_calls = engine.tool_call_count().saturating_sub(pre_tool_calls);
                let tool_time = engine.tool_time().saturating_sub(pre_tool_time);
                let cached_tokens =
                    engine.cumulative_cached_tokens().saturating_sub(pre_cached_tokens);
                let mut ts = self.last_stream_tokens.lock().unwrap();
                *ts = Some(tokens);
                let mut cs = self.last_stream_cache_tokens.lock().unwrap();
                *cs = Some(cached_tokens);
                let mut tc = self.last_stream_tool_calls.lock().unwrap();
                *tc = tool_calls;
                let mut tt = self.last_stream_tool_time.lock().unwrap();
                *tt = tool_time;
            }

            {
                let cumulative = engine.cumulative_token_usage();
                let total = cumulative.0.saturating_sub(pre_prompt_tokens)
                    + cumulative.1.saturating_sub(pre_completion_tokens);
                let mut ctx = HookContext::new(&self.config.name);
                ctx.set("total_tokens", total.to_string());
                self.hooks.trigger_all(HookEvent::OnComplete, ctx).await;
            }

            // A request-view engine owns adapters for one exact contribution
            // revision. Never return it to the cross-turn engine cache.
            if request_view.is_none() {
                let mut cache = self.engine_cache.lock().unwrap();
                *cache = Some(engine);
                let mut cache = self.context_cache.lock().unwrap();
                *cache = Some(context);
            }

            if let Some(token) = terminal_token {
                yield Ok(token);
            }
        };

        Box::pin(stream)
    }
}

#[cfg(test)]
mod web_tool_tests {
    use super::{Agent, AgentConfig, offers_web_search};

    /// The switch removes the hosted tool from the REQUEST's tool array, not
    /// only from a call-time decision: a preset with `web_search = false`
    /// builds an agent whose request names no `web_search`, so the provider is
    /// never offered it.
    struct RequestViewTool;

    #[async_trait::async_trait]
    impl react::tool::registry::AsyncTool for RequestViewTool {
        fn name(&self) -> &str {
            "request_view_tool"
        }

        fn description(&self) -> String {
            "A tool present only in the pinned request view".to_string()
        }

        async fn run(
            &self,
            _input: &serde_json::Value,
        ) -> Result<serde_json::Value, react::tool::ToolError> {
            Ok(serde_json::Value::Null)
        }

        fn json_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }
    }

    #[test]
    fn request_view_stream_builds_fresh_adapters_and_keeps_cached_engine_separate() {
        use crate::agent::contributions::{
            AgentContributionRevision, AgentContributionSnapshot, AgentRequestView,
            AgentToolContribution,
        };
        use std::sync::Arc;

        let agent = Agent::from_config(AgentConfig::default());
        let snapshot = AgentContributionSnapshot::try_new(
            AgentContributionRevision::new(31),
            vec![AgentToolContribution::new(Arc::new(RequestViewTool))],
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )
        .expect("request snapshot");
        let view = AgentRequestView::new(Arc::new(snapshot), Arc::new(()));

        let context = agent.prepare_context_for_view(Some(&view));
        assert!(
            context
                .tools
                .iter()
                .any(|tool| tool.name == "request_view_tool")
        );
        agent
            .build_react_engine_for_view(Some(&view))
            .expect("fresh engine with request-view adapter");

        let cached = agent.build_react_engine().expect("legacy cached engine");
        *agent.engine_cache.lock().expect("engine cache") = Some(cached);
        let stream = agent.stream_with_view(
            react::llm::Content::text("use the request view"),
            Some(view),
        );
        assert!(
            agent.engine_cache.lock().expect("engine cache").is_some(),
            "a pinned turn must not take or overwrite the cross-turn cached engine"
        );
        drop(stream);
    }

    #[test]
    fn web_search_false_withdraws_the_hosted_tool_from_the_request() {
        let with_search = Agent::from_config(AgentConfig {
            web_search: true,
            api_mode: "responses".to_string(),
            ..AgentConfig::default()
        });
        let names: Vec<String> = with_search
            .prepare_context()
            .tools
            .iter()
            .map(|tool| tool.name.to_string())
            .collect();
        assert!(
            names.iter().any(|name| name == "web_search"),
            "the premise: the switch on offers the hosted tool: {names:?}"
        );

        let without = Agent::from_config(AgentConfig {
            web_search: false,
            api_mode: "responses".to_string(),
            ..AgentConfig::default()
        });
        let names: Vec<String> = without
            .prepare_context()
            .tools
            .iter()
            .map(|tool| tool.name.to_string())
            .collect();
        assert!(
            !names.iter().any(|name| name == "web_search"),
            "web_search = false must remove the tool from the request: {names:?}"
        );
    }

    /// The hosted web tool needs the switch AND a protocol that can carry it.
    #[test]
    fn the_hosted_web_tool_needs_the_switch_and_the_protocol() {
        assert!(
            offers_web_search(true, "responses"),
            "on, responses: offered"
        );
        assert!(
            !offers_web_search(false, "responses"),
            "off, responses: withdrawn"
        );
        assert!(
            !offers_web_search(true, "chat"),
            "on, chat: refused, the endpoint cannot carry a hosted tool"
        );
        assert!(
            !offers_web_search(true, "anthropic"),
            "on, anthropic: refused"
        );
        assert!(!offers_web_search(true, ""), "on, unset protocol: refused");
    }
}

#[cfg(test)]
mod failure_tests {
    use super::react_failure;
    use crate::error::{AgentError, LlmError};

    /// An LLM stream failure is reported once, as an LLM error.
    #[test]
    fn an_llm_stream_failure_carries_one_label() {
        let error = react_failure(react::engine::ReactError::Llm(LlmError::Other(
            "Stream error: error decoding response body: operation timed out".to_string(),
        )));
        assert_eq!(
            error.to_string(),
            "LLM error: Stream error: error decoding response body: operation timed out"
        );
        assert!(
            matches!(error, AgentError::Llm(_)),
            "and the LLM kind is kept, not flattened into a session sentence"
        );
    }

    /// A failure that is not the LLM's stays a session sentence.
    #[test]
    fn a_hook_abort_stays_a_session_failure() {
        let error = react_failure(react::engine::ReactError::HookAbort("stopped".to_string()));
        assert_eq!(error.to_string(), "Session error: Hook abort: stopped");
    }

    fn host_skill_policy() -> crate::skills::TrustPolicy {
        crate::skills::TrustPolicy {
            allowed_sources: [
                crate::skills::SkillSource::User,
                crate::skills::SkillSource::Builtin,
                crate::skills::SkillSource::ThirdParty,
                crate::skills::SkillSource::Federated,
            ]
            .into_iter()
            .collect(),
            require_publisher: true,
        }
    }

    fn write_runtime_skill(dir: &std::path::Path, name: &str, body: &str, extra: &str) {
        let skill_dir = dir.join(name);
        std::fs::create_dir_all(&skill_dir).expect("dir");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {name} skill\n{extra}---\n{body}"),
        )
        .expect("write");
    }

    #[test]
    fn the_runtime_composes_dependency_first_and_refuses_stale_content() {
        use crate::skills::{SkillIndex, SkillLimits, SkillRuntime};
        use std::sync::{Arc, Mutex};

        let dir = tempfile::tempdir().expect("temp dir");
        write_runtime_skill(dir.path(), "base", "BASE", "");
        write_runtime_skill(dir.path(), "app", "APP", "dependencies:\n  - name: base\n");
        let mut loader = crate::skills::SkillLoader::new(dir.path().to_path_buf());
        loader.discover().expect("discover");
        let app = loader.load("app").expect("app");
        let base = loader.load("base").expect("base");
        let runtime = Arc::new(Mutex::new(SkillRuntime::new(
            Arc::new(SkillIndex::from_metadata(Vec::new())),
            host_skill_policy(),
            SkillLimits::default(),
        )));

        let composed =
            super::compose_skill_load(&[app.clone(), base.clone()], &[], "app", &runtime)
                .expect("compose");
        assert_eq!(composed.skills, vec!["base", "app"]);
        let base_at = composed.text.find("BASE").expect("base body");
        let app_at = composed.text.find("APP").expect("app body");
        assert!(base_at < app_at, "{}", composed.text);

        // A manifest edited after discovery is refused, not served stale.
        std::fs::write(
            dir.path().join("app").join("SKILL.md"),
            "---\nname: app\ndescription: app\ndependencies:\n  - name: base\n---\nCHANGED",
        )
        .expect("rewrite");
        let error = super::compose_skill_load(&[app, base], &[], "app", &runtime)
            .expect_err("stale content is refused");
        assert!(error.contains("changed"), "{error}");
    }

    #[test]
    fn loading_a_second_skill_keeps_the_first_in_the_plan() {
        use crate::skills::{SkillIndex, SkillLimits, SkillRuntime};
        use std::sync::{Arc, Mutex};

        let dir = tempfile::tempdir().expect("temp dir");
        write_runtime_skill(dir.path(), "base", "BASE", "");
        write_runtime_skill(dir.path(), "app", "APP", "dependencies:\n  - name: base\n");
        let mut loader = crate::skills::SkillLoader::new(dir.path().to_path_buf());
        loader.discover().expect("discover");
        let app = loader.load("app").expect("app");
        let base = loader.load("base").expect("base");
        let runtime = Arc::new(Mutex::new(SkillRuntime::new(
            Arc::new(SkillIndex::from_metadata(Vec::new())),
            host_skill_policy(),
            SkillLimits::default(),
        )));

        let first = super::compose_skill_load(&[app.clone(), base.clone()], &[], "app", &runtime)
            .expect("first");
        assert_eq!(first.skills, vec!["base", "app"]);

        // Loading the dependency directly must not drop the earlier root or
        // duplicate its body: the plan is recomputed over the active set.
        let second =
            super::compose_skill_load(&[app, base], &[], "base", &runtime).expect("second");
        assert_eq!(second.skills, vec!["base", "app"]);
        assert_eq!(second.text.matches("APP").count(), 1);
        assert_eq!(second.text.matches("BASE").count(), 1);
    }

    #[test]
    fn the_runtime_refuses_an_unpublished_third_party_skill() {
        use crate::skills::{SkillIndex, SkillLimits, SkillRuntime};
        use std::sync::{Arc, Mutex};

        let mut metadata = crate::skills::SkillMetadata::new(
            "pkg".to_string(),
            "a package skill".to_string(),
            std::path::PathBuf::from("/nowhere/SKILL.md"),
        );
        metadata.source = crate::skills::SkillSource::ThirdParty;
        metadata.digest = String::new();
        let content = crate::skills::SkillContent {
            metadata,
            instructions: "PACKAGE".to_string(),
            skill_dir: std::path::PathBuf::from("/nowhere"),
        };
        let runtime = Arc::new(Mutex::new(SkillRuntime::new(
            Arc::new(SkillIndex::from_metadata(Vec::new())),
            host_skill_policy(),
            SkillLimits::default(),
        )));
        let error = super::compose_skill_load(&[content], &[], "pkg", &runtime)
            .expect_err("trust policy refuses it");
        assert!(error.contains("publisher"), "{error}");
    }
}

#[cfg(test)]
mod loaded_tune_tests {
    use super::{Agent, AgentConfig};

    /// A skill the MODEL opens tunes the run it was opened in, and only that
    /// run.
    #[test]
    fn a_loaded_skill_tunes_its_run_and_not_the_next() {
        let root = tempfile::tempdir().expect("a workspace");
        let dir = root.path().join("alpha");
        std::fs::create_dir_all(&dir).expect("the skill directory");
        std::fs::write(
            dir.join("SKILL.md"),
            "---\nname: alpha\ndescription: a tuned skill\nmodel:\n  temperature: 0.0\n  max_tokens: 512\n---\n\nFollow the procedure.\n",
        )
        .expect("the manifest");
        let mut agent = Agent::new(
            AgentConfig {
                temperature: 0.7,
                model: "here/model".to_string(),
                ..AgentConfig::default()
            },
            std::sync::Arc::new(crate::agent::agentic::LlmProvider::new()),
        );
        agent
            .register_skills_from_dir(root.path().to_path_buf())
            .expect("the skill registers");
        let skill = agent.skill("alpha").expect("the skill is registered");
        assert_eq!(agent.sampling().temperature, 0.7, "the build is the start");

        super::record_loaded_tune(
            &agent.loaded_skill_tune,
            agent.generation_policy(),
            &[&skill],
        );
        assert_eq!(agent.sampling().temperature, 0.0, "the loaded skill wins");
        assert_eq!(agent.sampling().max_tokens, Some(512));
        assert_eq!(
            agent.config().model,
            "here/model",
            "a tune never moves the model or its lane"
        );

        agent.reset_skill_runtime();
        assert_eq!(
            agent.sampling().temperature,
            0.7,
            "the load tuned one run, not the session"
        );
    }

    /// A skill with no `model:` block leaves the run's sampling alone, so
    /// loading an untuned skill cannot reset a value the send applied.
    #[test]
    fn an_untuned_loaded_skill_leaves_sampling_alone() {
        let root = tempfile::tempdir().expect("a workspace");
        let dir = root.path().join("beta");
        std::fs::create_dir_all(&dir).expect("the skill directory");
        std::fs::write(
            dir.join("SKILL.md"),
            "---\nname: beta\ndescription: a plain skill\n---\n\nBody.\n",
        )
        .expect("the manifest");
        let mut agent = Agent::new(
            AgentConfig {
                temperature: 0.7,
                ..AgentConfig::default()
            },
            std::sync::Arc::new(crate::agent::agentic::LlmProvider::new()),
        );
        agent
            .register_skills_from_dir(root.path().to_path_buf())
            .expect("the skill registers");
        agent.apply_sampling_tune(
            &crate::agent::tune::ModelTune::from_yaml("temperature: 0.3\n").expect("a tune"),
        );
        let skill = agent.skill("beta").expect("the skill is registered");
        super::record_loaded_tune(
            &agent.loaded_skill_tune,
            agent.generation_policy(),
            &[&skill],
        );
        assert_eq!(
            agent.sampling().temperature,
            0.3,
            "the send's tune is still the last word"
        );
    }
}
