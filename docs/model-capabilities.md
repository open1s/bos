# Model Capability Discovery

Status: first delivery landed (issue #531). Code lives in
`crates/react/src/llm/capability/`; the BSH host reaches it through
`crates/bsh/src/settings/capability.rs`.

## Purpose

Context-window numbers are easy to get wrong because several different limits
are conflated:

- the model architecture's declared maximum (`context.total_max`, scope
  `model`),
- what the provider advertises or enforces (scope `provider`),
- what the deployment or runtime instance is configured for (scopes
  `deployment`, `runtime_instance`),
- what one request may carry (scope `request`), and
- the per-request input budget left after reserving output and prompt parts.

The subsystem separates discovery, evidence, resolution, caching and budgeting.
No provider HTTP call sits in agent or context-assembly code, and no default
context length (such as 4096) is ever invented: an unknown limit is `None`.

## Layers

| Module | Responsibility |
|---|---|
| `types.rs` | `ModelCapabilities`, `ContextCapabilities`, `CapabilityEvidence`, `CapabilityScope`, `EvidenceConfidence`, `ContextOverride`/`CapabilityOverrides`, `ContextBudgetRequest`/`ContextBudgetOutcome` |
| `provider.rs` | `CapabilityProvider` trait, `CapabilityDiscoveryRequest`/`Result`, registry, one adapter per provider family |
| `resolver.rs` | `resolve_capabilities` reconciles evidence; `calculate_context_budget` computes request budgets |
| `cache.rs` | `CapabilityCache` with separate model/runtime TTLs, deployment fingerprint, stale last-known-good, bounded JSON persistence |
| `service.rs` | `CapabilityService`: registry + cache, fresh-cache hits, explicit refresh, stale-on-error fallback |
| `gguf.rs` | GGUF metadata reader producing `context.total_max` evidence |

## Evidence

Every discovered fact is a `CapabilityEvidence` with:

- `capability` — normalized name (`context.total_max`, `context.input_max`,
  `generation.max_output`, …),
- `value` / `raw_value` — normalized and provider-supplied forms,
- `source` — stable id, label and the endpoint that was queried,
- `scope` — `model`, `provider`, `deployment`, `runtime_instance`, `request`,
- `confidence` — `verified`, `advertised`, `inferred`, `unknown`,
- `observed_at` — observation time, and `stale` when the cache expired it.

Adapters return evidence, not policy. Stale, ignored and conflicting evidence
is retained in `ModelCapabilities::evidence` and explained in `diagnostics`
(same-scope values that disagree, prompt-only vs total limits, unverified
quotes). A cached entry that expired is never presented as current: it is
marked `stale`, excluded from resolution, and returned as last-known-good with
a warning only when a live call fails.

## Resolution

`resolve_capabilities` derives scoped bounds — `architecture_max`,
`provider_max`, `runtime_max`, `request_max` — and the effective total:

```text
effective_total_max = min(known applicable bounds)
```

Only compatible semantics are compared: a prompt/input-only limit
(`context.input_max`) is kept in `input_max` and never used as total sequence
length. When no bound is known, `effective_total_max` stays `None`.

User overrides are typed (`ContextOverride`):

- `Cap { max_tokens }` — impose a stricter upper bound; supplied with no other
  evidence it becomes an explicit cap marked `inferred` (`assumed = true`),
  never `verified`;
- `Assume { tokens }` — fallback used only when discovery found no limit, and
  flagged unverified;
- `Ignore { source }` — exclude one evidence source; the exclusion is
  diagnosable in `diagnostics`.

## Request-time budget

`calculate_context_budget` takes the resolved total and reservations:

```text
max_input_tokens      = effective_total_max - requested_output_tokens
available_input_tokens = max_input_tokens - system - conversation - tools - other
```

Subtractions saturate: an oversized request yields an explicit underflow or
`unknown` outcome instead of wrapping, and a missing limit yields `Unknown`
rather than a guessed number. Context overflow stays a handled admission
result, not a discovery success.

## Cache

One cache entry holds both model and runtime evidence, but the two TTLs are
independent (`CapabilityCacheConfig`): model facts default to 7 days, runtime
facts to 1 hour, with a 30-day stale budget. Runtime evidence is invalidated
when the caller's deployment fingerprint changes. Entries restored from disk
are not trusted for runtime facts until revalidated. The service reads fresh
entries without a provider call, coalesces through the per-key lookup, and
supports `refresh` to bypass the cache.

## Provider coverage

| Adapter | What it queries | Evidence it can produce |
|---|---|---|
| OpenAI / OpenAI-compatible / oMLX / vLLM | `GET /models` | Model identity; a limit only when the list entry explicitly carries one (`context_length`, `context_window`, `max_context_length`, `max_input_tokens`, `input_token_limit`, `max_model_len`, or `top_provider.context_length`). Provider extensions are opt-in by field name and typed by scope. |
| OpenRouter | `GET /models` | The same fields; OpenRouter advertises `context_length` per model. |
| NVIDIA NIM | `GET /models`, optional `/models/{id}`, `/metadata`, `/manifest` at standard/comprehensive levels | Model identity plus deployment/runtime limits when the deployed NIM version answers; an unsupported probe is a warning and `partial = true`, never a fabricated value. `/tokenize` is not assumed to exist. |
| Anthropic | `GET /v1/models`, `GET /v1/models/{id}` | Model identity and advertised limits as published. |
| Ollama | `GET /api/tags`, `GET /api/show` | Model-declared architecture limit and the runtime `num_ctx` as deployment evidence. |
| SGLang | `GET /models`, optional `GET /get_server_info` | Advertised list limits and the configured sequence limit as runtime-instance evidence when supported. |
| Hugging Face | `GET {model}/raw/main/config.json`, `tokenizer_config.json` | Architecture-declared values, `advertised` and model-scoped — not runtime-verified. |
| GGUF | Local file metadata (`gguf.rs`) | Declared context length from the GGUF header, model-scoped and advertised; not proof the runtime allocates it. |

## Known limitations

- OpenAI-compatible `/models` endpoints are not assumed to advertise context;
  most self-hosted deployments do not, so their context remains unknown until
  a provider-specific adapter (NIM metadata, Ollama `/api/show`, SGLang
  `get_server_info`) or an explicit user override supplies it.
- Model metadata may advertise a theoretical limit a deployment cannot serve.
  Resolution keeps both as separate scopes and takes the minimum.
- Token counts are estimates unless a model tokenizer is consulted; an
  estimate is never reported as verified.
- vLLM and oMLX currently use the OpenAI-compatible list adapter only; their
  deployment configuration files are not parsed.
- GGUF metadata reports what the file declares; the actual allocated context
  is a runtime fact the file does not carry.

## Host integration

- **Model management** (`crates/bsh/src/ui/shell.rs fetch_models`): the models
  picker runs `CapabilityService::discover` through `settings::capability`,
  which infers the adapter from the provider (id, base URL, protocol). Only
  windows a provider actually advertises are stored on the picked leaves;
  models without declared metadata are added with no `context_window`, and
  the row then reports the id-based estimate as *detected* or *unknown*.
- **Resolution** (`crates/bsh/src/settings/resolve.rs`): an explicit
  `context_window` on the model leaf wins, then a recognised family size from
  the model id fills in, then the workspace `context_budget`. A workspace
  budget of `0` still disables compaction.
- The persisted cache lives next to the host settings
  (`default_cache_path(settings::dir())`).

## Tests

Unit and fixture tests live with each module: resolver rules (strictest bound,
conflicts, overrides, unknown stays `None`, prompt-only vs total, budget
saturation), cache (TTLs, stale, fingerprint, persistence), service (fresh hit,
refresh, stale-on-error, error classification), and provider adapters over
recorded JSON fixtures (NIM, Ollama, OpenAI-compatible, Anthropic, Hugging
Face, SGLang, unauthorized/malformed/timeout responses, missing metadata).
