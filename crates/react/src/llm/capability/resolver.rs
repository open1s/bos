//! Reconciles evidence into applicable upper bounds without losing provenance.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use super::types::{
    CapabilityDiagnostic, CapabilityEvidence, CapabilityOverrides, CapabilityScope,
    ContextCapabilities, EvidenceConfidence, GenerationCapabilities, ModelCapabilities,
};

/// Context evidence capability name for total sequence length.
pub const CAP_CONTEXT_TOTAL: &str = "context.total_max";
/// Context evidence capability name for prompt/input-only capacity.
pub const CAP_CONTEXT_INPUT: &str = "context.input_max";
/// Generation evidence capability name for the output cap.
pub const CAP_GENERATION_OUTPUT: &str = "generation.max_output";

#[derive(Debug, Clone, Copy, Default)]
struct Bound {
    value: Option<u64>,
    confidence: Option<EvidenceConfidence>,
}

impl Bound {
    fn observe(&mut self, value: u64, confidence: EvidenceConfidence) {
        match self.value {
            Some(current) if current < value => {}
            Some(current) if current == value => {
                if rank(confidence) > rank(self.confidence.unwrap_or_default()) {
                    self.confidence = Some(confidence);
                }
            }
            _ => {
                self.value = Some(value);
                self.confidence = Some(confidence);
            }
        }
    }
}

fn rank(confidence: EvidenceConfidence) -> u8 {
    match confidence {
        EvidenceConfidence::Verified => 3,
        EvidenceConfidence::Advertised => 2,
        EvidenceConfidence::Inferred => 1,
        EvidenceConfidence::Unknown => 0,
    }
}

fn weakest(left: EvidenceConfidence, right: EvidenceConfidence) -> EvidenceConfidence {
    if rank(left) <= rank(right) {
        left
    } else {
        right
    }
}

/// Resolve collected evidence and typed user overrides for one model.
pub fn resolve_capabilities(
    model_id: &str,
    provider_id: &str,
    evidence: &[CapabilityEvidence],
    overrides: &CapabilityOverrides,
) -> ModelCapabilities {
    let ignored = overrides.ignored_sources();
    let mut resolved = ModelCapabilities {
        model_id: model_id.to_string(),
        provider_id: provider_id.to_string(),
        evidence: evidence.to_vec(),
        ..ModelCapabilities::default()
    };

    // Track conflicts per (capability, scope) so two values with different
    // semantics are never silently merged.
    let mut seen: BTreeMap<(String, CapabilityScope), BTreeSet<u64>> = BTreeMap::new();
    let mut architecture = Bound::default();
    let mut runtime = Bound::default();
    let mut provider = Bound::default();
    let mut request = Bound::default();
    let mut input_bound = Bound::default();
    let mut output_bound = Bound::default();

    for item in evidence {
        if ignored.iter().any(|source| {
            item.source.id == *source || item.source.label.as_deref() == Some(*source)
        }) {
            resolved.diagnostics.push(
                CapabilityDiagnostic::new(
                    "source_ignored",
                    format!("ignored evidence from {}", item.source.id),
                )
                .for_capability(item.capability.clone()),
            );
            continue;
        }
        if item.stale {
            resolved.diagnostics.push(
                CapabilityDiagnostic::new(
                    "evidence_stale",
                    format!(
                        "stale evidence from {} was retained but not applied",
                        item.source.id
                    ),
                )
                .for_capability(item.capability.clone()),
            );
            continue;
        }
        if item.capability == CAP_CONTEXT_TOTAL || item.capability == CAP_CONTEXT_INPUT {
            let Some(tokens) = item.tokens() else {
                resolved.diagnostics.push(
                    CapabilityDiagnostic::new(
                        "invalid_evidence",
                        format!("{} reported a non-positive token count", item.source.id),
                    )
                    .for_capability(item.capability.clone()),
                );
                continue;
            };
            seen.entry((item.capability.clone(), item.scope))
                .or_default()
                .insert(tokens);
            if item.confidence == EvidenceConfidence::Inferred
                || item.confidence == EvidenceConfidence::Unknown
            {
                resolved.diagnostics.push(
                    CapabilityDiagnostic::new(
                        "unverified_evidence",
                        format!(
                            "{} evidence from {} is not a verified or advertised bound",
                            item.capability, item.source.id
                        ),
                    )
                    .for_capability(item.capability.clone()),
                );
                continue;
            }
            if item.capability == CAP_CONTEXT_INPUT {
                input_bound.observe(tokens, item.confidence);
                continue;
            }
            match item.scope {
                CapabilityScope::Model => architecture.observe(tokens, item.confidence),
                CapabilityScope::Provider => provider.observe(tokens, item.confidence),
                CapabilityScope::Deployment | CapabilityScope::RuntimeInstance => {
                    runtime.observe(tokens, item.confidence)
                }
                CapabilityScope::Request => request.observe(tokens, item.confidence),
            }
        } else if item.capability == CAP_GENERATION_OUTPUT {
            if let Some(tokens) = item.tokens()
                && matches!(
                    item.confidence,
                    EvidenceConfidence::Verified | EvidenceConfidence::Advertised
                )
            {
                output_bound.observe(tokens, item.confidence);
            }
        } else if item.capability.starts_with("modality.") {
            if let Some(list) = item.value.as_array() {
                let target = if item.capability == "modality.input" {
                    &mut resolved.modalities.input
                } else if item.capability == "modality.output" {
                    &mut resolved.modalities.output
                } else {
                    continue;
                };
                for value in list.iter().filter_map(Value::as_str) {
                    let value = value.trim().to_ascii_lowercase();
                    if !value.is_empty() && !target.contains(&value) {
                        target.push(value);
                    }
                }
            }
        } else if item.capability.starts_with("feature.")
            && let Some(enabled) = item.value.as_bool()
        {
            let slot = match item.capability.as_str() {
                "feature.tools" => &mut resolved.features.tools,
                "feature.reasoning" => &mut resolved.features.reasoning,
                "feature.streaming" => &mut resolved.features.streaming,
                "feature.structured_output" => &mut resolved.features.structured_output,
                _ => continue,
            };
            if slot.is_some_and(|existing| existing != enabled) {
                resolved.diagnostics.push(
                    CapabilityDiagnostic::new(
                        "conflicting_evidence",
                        format!("{} was advertised as both true and false", item.capability),
                    )
                    .for_capability(item.capability.clone()),
                );
            }
            *slot = Some(slot.map_or(enabled, |existing| existing && enabled));
        }
    }

    // A deployment/provider maximum recorded under the generic context total
    // is classified by scope. Providers that distinguish their own limit use
    // `context.provider_max` above.
    for ((capability, scope), values) in &seen {
        if values.len() > 1 {
            let joined = values
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            resolved.diagnostics.push(
                CapabilityDiagnostic::new(
                    "conflicting_evidence",
                    format!(
                        "conflicting {capability} values for {scope:?}: {joined}; resolution uses the strictest upper bound"
                    ),
                )
                .for_capability(capability.clone()),
            );
        }
    }

    // Keep prompt-only evidence out of the total limit; record why.
    if input_bound.value.is_some() && architecture.value.is_none() && runtime.value.is_none() {
        resolved.diagnostics.push(
            CapabilityDiagnostic::new(
                "prompt_only_limit",
                "only a prompt/input-only limit was advertised; it is not used as the total sequence limit",
            )
            .for_capability(CAP_CONTEXT_INPUT),
        );
    }

    let mut effective = architecture.value;
    let mut effective_confidence = architecture.confidence;
    for bound in [runtime, provider, request] {
        if let Some(value) = bound.value {
            match effective {
                Some(current) if current <= value => {}
                _ => {
                    effective = Some(value);
                    effective_confidence = bound.confidence;
                }
            }
        }
        // A stricter bound can be equal to the current total while carrying a
        // weaker confidence; never report it stronger than its evidence.
        if effective == bound.value
            && let (Some(left), Some(right)) = (effective_confidence, bound.confidence)
        {
            effective_confidence = Some(weakest(left, right));
        }
    }

    let mut assumed = false;
    if let Some(cap) = overrides.cap_max() {
        match effective {
            Some(current) if current < cap => {}
            _ => {
                effective = Some(cap);
                effective_confidence = Some(EvidenceConfidence::Inferred);
            }
        }
        resolved.evidence.push(CapabilityEvidence {
            capability: CAP_CONTEXT_TOTAL.to_string(),
            value: Value::from(cap),
            raw_value: None,
            source: super::types::CapabilitySource::new("user.cap", "explicit user cap"),
            scope: CapabilityScope::Request,
            confidence: EvidenceConfidence::Inferred,
            observed_at: None,
            stale: false,
        });
    }
    if effective.is_none()
        && let Some(assumed_value) = overrides.assumed_max()
    {
        effective = Some(assumed_value);
        effective_confidence = Some(EvidenceConfidence::Inferred);
        assumed = true;
        resolved.evidence.push(CapabilityEvidence {
            capability: CAP_CONTEXT_TOTAL.to_string(),
            value: Value::from(assumed_value),
            raw_value: None,
            source: super::types::CapabilitySource::new("user.assume", "explicit user assumption"),
            scope: CapabilityScope::Request,
            confidence: EvidenceConfidence::Inferred,
            observed_at: None,
            stale: false,
        });
        resolved.diagnostics.push(
            CapabilityDiagnostic::new(
                "assumed_context",
                "context total came from an explicit user assumption and is unverified",
            )
            .for_capability(CAP_CONTEXT_TOTAL),
        );
    }

    resolved.context = ContextCapabilities {
        architecture_max: architecture.value,
        runtime_max: runtime.value,
        provider_max: provider.value,
        request_max: request.value,
        effective_total_max: effective,
        input_max: input_bound.value,
        effective_confidence,
        assumed,
    };
    resolved.generation = GenerationCapabilities {
        max_output_tokens: output_bound.value,
    };
    resolved
}

/// Resolve only the context view, convenience for callers that only budget.
pub fn resolve_context(
    model_id: &str,
    provider_id: &str,
    evidence: &[CapabilityEvidence],
    overrides: &CapabilityOverrides,
) -> ContextCapabilities {
    resolve_capabilities(model_id, provider_id, evidence, overrides).context
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::capability::types::{
        CapabilitySource, ContextBudgetOutcome, ContextBudgetRequest, calculate_context_budget,
    };
    use chrono::Utc;

    fn evidence(
        capability: &str,
        tokens: u64,
        source: &str,
        scope: CapabilityScope,
        confidence: EvidenceConfidence,
    ) -> CapabilityEvidence {
        CapabilityEvidence {
            capability: capability.to_string(),
            value: Value::from(tokens),
            raw_value: Some(Value::from(tokens)),
            source: CapabilitySource::new(source, source),
            scope,
            confidence,
            observed_at: Some(Utc::now()),
            stale: false,
        }
    }

    #[test]
    fn effective_total_is_the_strictest_known_bound() {
        let facts = vec![
            evidence(
                CAP_CONTEXT_TOTAL,
                128_000,
                "model.config",
                CapabilityScope::Model,
                EvidenceConfidence::Advertised,
            ),
            evidence(
                CAP_CONTEXT_TOTAL,
                32_000,
                "runtime.info",
                CapabilityScope::RuntimeInstance,
                EvidenceConfidence::Verified,
            ),
        ];
        let resolved = resolve_capabilities("m", "p", &facts, &CapabilityOverrides::default());
        assert_eq!(resolved.context.architecture_max, Some(128_000));
        assert_eq!(resolved.context.runtime_max, Some(32_000));
        assert_eq!(resolved.context.effective_total_max, Some(32_000));
        assert_eq!(resolved.evidence.len(), 2);
    }

    #[test]
    fn unknown_stays_none_and_prompt_only_is_not_total() {
        let facts = vec![evidence(
            CAP_CONTEXT_INPUT,
            16_000,
            "provider.models",
            CapabilityScope::Deployment,
            EvidenceConfidence::Advertised,
        )];
        let resolved = resolve_capabilities("m", "p", &facts, &CapabilityOverrides::default());
        assert_eq!(resolved.context.effective_total_max, None);
        assert_eq!(resolved.context.input_max, Some(16_000));
        assert!(
            resolved
                .diagnostics
                .iter()
                .any(|diag| diag.code == "prompt_only_limit")
        );
    }

    #[test]
    fn conflicting_values_are_retained_and_diagnosed() {
        let facts = vec![
            evidence(
                CAP_CONTEXT_TOTAL,
                128_000,
                "provider.a",
                CapabilityScope::Deployment,
                EvidenceConfidence::Advertised,
            ),
            evidence(
                CAP_CONTEXT_TOTAL,
                64_000,
                "provider.b",
                CapabilityScope::Deployment,
                EvidenceConfidence::Advertised,
            ),
        ];
        let resolved = resolve_capabilities("m", "p", &facts, &CapabilityOverrides::default());
        assert_eq!(resolved.evidence.len(), 2);
        assert_eq!(resolved.context.effective_total_max, Some(64_000));
        assert!(
            resolved
                .diagnostics
                .iter()
                .any(|diag| diag.code == "conflicting_evidence")
        );
    }

    #[test]
    fn overrides_are_typed_cap_assume_and_ignore() {
        let facts = vec![evidence(
            CAP_CONTEXT_TOTAL,
            128_000,
            "provider.models",
            CapabilityScope::Deployment,
            EvidenceConfidence::Advertised,
        )];
        let capped =
            resolve_capabilities("m", "p", &facts, &CapabilityOverrides::new().cap(64_000));
        assert_eq!(capped.context.effective_total_max, Some(64_000));
        assert_eq!(
            capped.context.effective_confidence,
            Some(EvidenceConfidence::Inferred)
        );
        assert!(!capped.context.assumed);

        let ignored = resolve_capabilities(
            "m",
            "p",
            &facts,
            &CapabilityOverrides::new().ignore("provider.models"),
        );
        assert_eq!(ignored.context.effective_total_max, None);
        assert!(
            ignored
                .diagnostics
                .iter()
                .any(|diag| diag.code == "source_ignored")
        );

        let assumed = resolve_capabilities(
            "m",
            "p",
            &ignored.evidence[..0],
            &CapabilityOverrides::new().assume(32_000),
        );
        assert_eq!(assumed.context.effective_total_max, Some(32_000));
        assert_eq!(
            assumed.context.effective_confidence,
            Some(EvidenceConfidence::Inferred)
        );
        assert!(assumed.context.assumed);
    }

    #[test]
    fn stale_evidence_is_not_current() {
        let mut fact = evidence(
            CAP_CONTEXT_TOTAL,
            128_000,
            "runtime.info",
            CapabilityScope::RuntimeInstance,
            EvidenceConfidence::Verified,
        );
        fact.stale = true;
        let resolved = resolve_capabilities("m", "p", &[fact], &CapabilityOverrides::default());
        assert_eq!(resolved.context.effective_total_max, None);
        assert_eq!(resolved.evidence.len(), 1);
        assert!(
            resolved
                .diagnostics
                .iter()
                .any(|diag| diag.code == "evidence_stale")
        );
    }

    #[test]
    fn budget_reserves_output_and_prompt_without_underflow() {
        let facts = vec![evidence(
            CAP_CONTEXT_TOTAL,
            10_000,
            "runtime",
            CapabilityScope::RuntimeInstance,
            EvidenceConfidence::Verified,
        )];
        let mut resolved = resolve_capabilities("m", "p", &facts, &CapabilityOverrides::default());
        resolved.context.input_max = Some(8_000);
        let fits = calculate_context_budget(
            &resolved,
            &ContextBudgetRequest {
                system_tokens: 1_000,
                conversation_tokens: 4_000,
                tool_payload_tokens: 500,
                other_reserved_tokens: 500,
                requested_output_tokens: Some(2_000),
                request_max_tokens: None,
                estimates: true,
            },
        );
        assert_eq!(fits.max_input_tokens, Some(8_000));
        assert_eq!(fits.reserved_prompt_tokens, 6_000);
        assert_eq!(fits.available_input_tokens, Some(2_000));
        assert_eq!(
            fits.outcome,
            ContextBudgetOutcome::Fits {
                available_input_tokens: 2_000
            }
        );
        assert!(fits.estimates);

        let exceeds = calculate_context_budget(
            &resolved,
            &ContextBudgetRequest {
                system_tokens: 9_000,
                ..Default::default()
            },
        );
        assert_eq!(
            exceeds.outcome,
            ContextBudgetOutcome::Exceeds {
                shortfall_tokens: 1_000
            }
        );

        let no_output = calculate_context_budget(
            &resolved,
            &ContextBudgetRequest {
                requested_output_tokens: Some(10_000),
                ..Default::default()
            },
        );
        assert_eq!(no_output.outcome, ContextBudgetOutcome::NoCapacityForOutput);

        let unknown = calculate_context_budget(
            &ModelCapabilities::unknown("m", "p"),
            &ContextBudgetRequest::default(),
        );
        assert_eq!(unknown.outcome, ContextBudgetOutcome::UnknownLimit);
        assert_eq!(unknown.total_limit, None);
    }

    #[test]
    fn generation_modalities_and_features_are_resolved() {
        let mut facts = vec![evidence(
            CAP_GENERATION_OUTPUT,
            8_192,
            "provider.models",
            CapabilityScope::Deployment,
            EvidenceConfidence::Advertised,
        )];
        facts.push(CapabilityEvidence {
            capability: "modality.input".to_string(),
            value: serde_json::json!(["text", "image"]),
            raw_value: None,
            source: CapabilitySource::new("provider.models", "models"),
            scope: CapabilityScope::Model,
            confidence: EvidenceConfidence::Advertised,
            observed_at: None,
            stale: false,
        });
        facts.push(CapabilityEvidence {
            capability: "feature.tools".to_string(),
            value: Value::Bool(true),
            raw_value: None,
            source: CapabilitySource::new("provider.models", "models"),
            scope: CapabilityScope::Model,
            confidence: EvidenceConfidence::Advertised,
            observed_at: None,
            stale: false,
        });
        let resolved = resolve_capabilities("m", "p", &facts, &CapabilityOverrides::default());
        assert_eq!(resolved.generation.max_output_tokens, Some(8_192));
        assert_eq!(resolved.modalities.input, ["text", "image"]);
        assert_eq!(resolved.features.tools, Some(true));
    }

    #[test]
    fn every_override_variant_serializes_as_a_tagged_mode() {
        let overrides = CapabilityOverrides::new()
            .cap(1000)
            .assume(2000)
            .ignore("source");
        let json = serde_json::to_value(&overrides).unwrap();
        let modes: Vec<&str> = json["context"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["mode"].as_str().unwrap())
            .collect();
        assert_eq!(modes, ["cap", "assume", "ignore"]);
        let back: CapabilityOverrides = serde_json::from_value(json).unwrap();
        assert_eq!(back, overrides);
        assert_eq!(back.cap_max(), Some(1000));
        assert_eq!(back.assumed_max(), Some(2000));
        assert_eq!(back.ignored_sources(), ["source"]);
    }
}
