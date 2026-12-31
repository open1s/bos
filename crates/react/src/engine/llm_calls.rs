use super::*;

/// Rebuild the typed request from the LIVE session and context immediately
/// before a provider call (issue #427). Every retry and every ReAct step gets
/// its own immutable snapshot, including tool results produced since the last
/// call.
fn refresh_provider_snapshot<S: ReactSession, C: ReactContext>(
    request: &mut LlmRequest,
    persona: &Option<String>,
    session: &S,
    context: &C,
) {
    let mut provider = request.provider_request.take().unwrap_or_default();
    provider.model = request.model.clone();
    provider.input = request.input.clone();
    provider.temperature = request.temperature;
    provider.max_tokens = request.max_tokens;
    provider.reasoning_effort = request.reasoning_effort;
    provider.api_mode = request.api_mode;
    provider.messages = session
        .history()
        .map(<[LlmMessage]>::to_vec)
        .unwrap_or_default();
    provider.tools = context
        .tools()
        .map(<[crate::llm::LlmTool]>::to_vec)
        .unwrap_or_default();
    if let Some(persona) = persona {
        provider.system_prompt = Some(persona.clone());
    }
    provider.host_guidance = request.host_guidance.clone();
    if !request.context_blocks.is_empty() {
        provider.context_blocks = request.context_blocks.clone();
    }
    provider.dedup_context();
    request.provider_request = Some(provider);
}

impl<A: ReActApp> ReActEngine<A> {
    /// Whether an LLM error is worth retrying.
    fn is_transient_error(err: &LlmError) -> bool {
        err.is_retryable()
    }

    /// Call LLM with optional resilience wrapper and retry on transient errors.
    pub async fn call_llm(
        &mut self,
        persona: Option<String>,
        mut request: LlmRequest,
        session: &mut A::Session,
        context: &mut A::Context,
    ) -> Result<LlmResponse, ReactError>
    where
        A::Session: ReactSession,
    {
        self.apply_model_routing(&mut request, &*context).await;
        refresh_provider_snapshot(&mut request, &persona, session, context);
        let max_retries = self
            .resilience
            .as_ref()
            .map(|r| r.rate_limit_config().max_retries)
            .unwrap_or(self.max_retries);

        let mut attempt = 0;
        let t0 = std::time::Instant::now();

        loop {
            let t_iter = std::time::Instant::now();
            let result = if let Some(resilience) = &self.resilience {
                resilience.acquire().await.map_err(ReactError::from)?;
                resilience.check_circuit().map_err(ReactError::from)?;
                self.llm
                    .complete(persona.clone(), request.clone(), session, context)
                    .await
            } else {
                self.llm
                    .complete(persona.clone(), request.clone(), session, context)
                    .await
            };
            info!(
                "[TIMING] call_llm attempt {}: {:?}",
                attempt,
                t_iter.elapsed()
            );

            // Record outcome in circuit breaker so it learns from actual LLM results
            if let Some(ref resilience) = self.resilience {
                match &result {
                    Ok(_) => resilience.record_success(),
                    Err(_) => resilience.record_failure(),
                }
            }

            if let Some(usage) = result.as_ref().ok().and_then(|r| r.usage()) {
                self.token_counter.update_from_response(usage);
            }

            // If successful, return
            if result.is_ok() {
                info!(
                    "[TIMING] call_llm total (attempt {}): {:?}",
                    attempt,
                    t0.elapsed()
                );
                return result.map_err(ReactError::from);
            }

            // Check if error is transient and we should retry
            let should_retry = if let Err(ref err) = result {
                Self::is_transient_error(err)
            } else {
                false
            };

            if !should_retry {
                info!(
                    "[TIMING] call_llm total (non-retry error): {:?}",
                    t0.elapsed()
                );
                return result.map_err(ReactError::from);
            }

            if attempt >= max_retries {
                info!("[TIMING] call_llm total (max retries): {:?}", t0.elapsed());
                return result.map_err(ReactError::from);
            }
            attempt += 1;

            // Exponential backoff from the configured base, capped at 6x so
            // a large retry budget cannot overflow the shift or the delay.
            let backoff = self
                .resilience
                .as_ref()
                .map(|r| r.rate_limit_config().retry_backoff)
                .unwrap_or(std::time::Duration::from_millis(500));
            let factor = 1u32.checked_shl(attempt - 1).unwrap_or(u32::MAX).min(6);
            let delay = backoff * factor;
            info!("[TIMING] call_llm retrying after {:?} delay", delay);
            match &self.resilience {
                Some(resilience) => resilience.backoff(delay).await,
                None => tokio::time::sleep(delay).await,
            }
        }
    }

    /// Call LLM for streaming with optional resilience wrapper.
    /// Returns an owned stream that doesn't borrow from self, allowing tool calls
    /// to be executed immediately within the stream loop.
    pub async fn call_llm_stream(
        &self,
        persona: Option<String>,
        mut request: LlmRequest,
        session: &mut A::Session,
        context: &mut A::Context,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<StreamToken, LlmError>> + Send>>, ReactError>
    where
        A::Session: ReactSession,
    {
        self.apply_model_routing(&mut request, &*context).await;
        refresh_provider_snapshot(&mut request, &persona, session, context);
        let max_retries = self
            .resilience
            .as_ref()
            .map(|r| r.rate_limit_config().max_retries)
            .unwrap_or(self.max_retries);
        let backoff = self
            .resilience
            .as_ref()
            .map(|r| r.rate_limit_config().retry_backoff)
            .unwrap_or(std::time::Duration::from_millis(500));

        let mut attempt = 0u32;
        loop {
            let result = if let Some(resilience) = &self.resilience {
                resilience.acquire().await.map_err(ReactError::from)?;
                resilience.check_circuit().map_err(ReactError::from)?;

                self.llm
                    .stream_complete(persona.clone(), request.clone(), session, context)
                    .await
            } else {
                self.llm
                    .stream_complete(persona.clone(), request.clone(), session, context)
                    .await
            };

            // Record outcome in circuit breaker so it learns from actual LLM results
            if let Some(ref resilience) = self.resilience {
                match &result {
                    Ok(_) => resilience.record_success(),
                    Err(_) => resilience.record_failure(),
                }
            }

            match result {
                Ok(stream) => return Ok(stream),
                Err(error) => {
                    if !Self::is_transient_error(&error) || attempt >= max_retries {
                        return Err(ReactError::from(error));
                    }
                    attempt += 1;
                    // The same exponential backoff `call_llm` uses, so both
                    // paths wait the same way on the same provider.
                    let factor = 1u32.checked_shl(attempt - 1).unwrap_or(u32::MAX).min(6);
                    let delay = backoff * factor;
                    info!("[TIMING] call_llm_stream retrying after {:?}", delay);
                    match &self.resilience {
                        Some(resilience) => resilience.backoff(delay).await,
                        None => tokio::time::sleep(delay).await,
                    }
                }
            }
        }
    }
}
