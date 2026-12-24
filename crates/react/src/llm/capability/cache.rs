//! Bounded, scope-aware cache for discovered capability evidence.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::provider::CapabilityDiscoveryResult;
use super::types::CapabilityScope;

/// Cache lifetimes and stale policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CapabilityCacheConfig {
    /// Lifetime of model/provider facts.
    pub model_ttl: Duration,
    /// Lifetime of deployment/runtime facts.
    pub runtime_ttl: Duration,
    /// How long an expired entry may still be returned on provider error.
    pub stale_budget: Duration,
    /// Whether stale last-known-good may be returned on provider error.
    pub stale_if_error: bool,
}

impl Default for CapabilityCacheConfig {
    fn default() -> Self {
        Self {
            model_ttl: Duration::from_secs(7 * 24 * 60 * 60),
            runtime_ttl: Duration::from_secs(60 * 60),
            stale_budget: Duration::from_secs(30 * 24 * 60 * 60),
            stale_if_error: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct CachedEntry {
    result: CapabilityDiscoveryResult,
    fetched_at: DateTime<Utc>,
    fetched_unix_secs: u64,
    runtime_fingerprint: Option<String>,
    has_runtime_facts: bool,
    #[serde(skip)]
    restored_from_disk: bool,
}

impl Default for CachedEntry {
    fn default() -> Self {
        Self {
            result: CapabilityDiscoveryResult::default(),
            fetched_at: DateTime::<Utc>::UNIX_EPOCH,
            fetched_unix_secs: 0,
            runtime_fingerprint: None,
            has_runtime_facts: false,
            restored_from_disk: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
struct PersistedCache {
    entries: HashMap<String, CachedEntry>,
}

/// Outcome of looking up one cache key.
#[derive(Debug, Clone)]
pub struct CacheLookup {
    /// The cached discovery result.
    pub result: CapabilityDiscoveryResult,
    /// Whether the entry is still fresh and usable without a provider call.
    pub fresh: bool,
}

/// Scope-aware capability cache with optional bounded JSON persistence.
pub struct CapabilityCache {
    entries: Mutex<HashMap<String, CachedEntry>>,
    config: CapabilityCacheConfig,
    path: Option<PathBuf>,
}

impl CapabilityCache {
    /// Memory-only cache.
    pub fn new(config: CapabilityCacheConfig) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            config,
            path: None,
        }
    }

    /// Cache backed by a bounded JSON file. Entries restored from disk are
    /// treated as persisted-only, so runtime facts must be revalidated.
    pub fn persistent(path: impl Into<PathBuf>, config: CapabilityCacheConfig) -> Self {
        let path = path.into();
        let mut cache = Self {
            entries: Mutex::new(HashMap::new()),
            config,
            path: Some(path.clone()),
        };
        cache.load_from_disk(&path);
        cache
    }

    /// Current policy.
    pub fn config(&self) -> &CapabilityCacheConfig {
        &self.config
    }

    fn load_from_disk(&mut self, path: &Path) {
        let Ok(text) = std::fs::read_to_string(path) else {
            return;
        };
        let Ok(persisted) = serde_json::from_str::<PersistedCache>(&text) else {
            return;
        };
        let mut entries = HashMap::new();
        for (key, mut entry) in persisted.entries {
            // Persisted model facts are allowed; runtime facts need a live
            // revalidation. Marking restored entries makes lookup do that.
            entry.restored_from_disk = true;
            entries.insert(key, entry);
        }
        *self.entries.lock().expect("capability cache lock") = entries;
    }

    fn save_to_disk(&self, entries: &HashMap<String, CachedEntry>) {
        let Some(path) = &self.path else {
            return;
        };
        let persisted = PersistedCache {
            entries: entries.clone(),
        };
        let Ok(json) = serde_json::to_string_pretty(&persisted) else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let temp = path.with_extension("json.tmp");
        if std::fs::write(&temp, json).is_ok() {
            let _ = std::fs::rename(temp, path);
        }
    }

    /// Look up an entry without refreshing.
    pub fn lookup(
        &self,
        key: &str,
        runtime_fingerprint: Option<&str>,
        now: DateTime<Utc>,
    ) -> Option<CacheLookup> {
        let entries = self.entries.lock().expect("capability cache lock");
        let entry = entries.get(key)?;
        let now = now.timestamp().max(0) as u64;
        if now.saturating_sub(entry.fetched_unix_secs) > self.config.stale_budget.as_secs() {
            return None;
        }
        let age = now.saturating_sub(entry.fetched_unix_secs);
        let model_fresh = age <= self.config.model_ttl.as_secs();
        let runtime_fresh = !entry.has_runtime_facts
            || (!entry.restored_from_disk
                && age <= self.config.runtime_ttl.as_secs()
                && fingerprint_matches(entry.runtime_fingerprint.as_deref(), runtime_fingerprint));
        let fresh = model_fresh && runtime_fresh;
        let mut result = entry.result.clone();
        result.from_cache = true;
        result.stale = !fresh;
        Some(CacheLookup { result, fresh })
    }

    /// Return an expired entry as last-known-good when allowed.
    pub fn lookup_last_known_good(
        &self,
        key: &str,
        runtime_fingerprint: Option<&str>,
        now: DateTime<Utc>,
    ) -> Option<CacheLookup> {
        if !self.config.stale_if_error {
            return None;
        }
        let mut lookup = self.lookup(key, runtime_fingerprint, now)?;
        lookup.fresh = false;
        lookup.result.stale = true;
        Some(lookup)
    }

    /// Store one discovery result under a key.
    pub fn insert(
        &self,
        key: impl Into<String>,
        result: CapabilityDiscoveryResult,
        runtime_fingerprint: Option<String>,
        now: DateTime<Utc>,
    ) {
        let has_runtime_facts = result.models.iter().any(|model| {
            model.evidence.iter().any(|fact| {
                matches!(
                    fact.scope,
                    CapabilityScope::Deployment | CapabilityScope::RuntimeInstance
                )
            })
        });
        let entry = CachedEntry {
            result,
            fetched_at: now,
            fetched_unix_secs: now.timestamp().max(0) as u64,
            runtime_fingerprint,
            has_runtime_facts,
            restored_from_disk: false,
        };
        let mut entries = self.entries.lock().expect("capability cache lock");
        entries.insert(key.into(), entry);
        self.save_to_disk(&entries);
    }

    /// Remove one key.
    pub fn invalidate(&self, key: &str) {
        let mut entries = self.entries.lock().expect("capability cache lock");
        entries.remove(key);
        self.save_to_disk(&entries);
    }

    /// Remove all entries.
    pub fn clear(&self) {
        let mut entries = self.entries.lock().expect("capability cache lock");
        entries.clear();
        self.save_to_disk(&entries);
    }

    /// Number of entries, useful for bounded-cache checks.
    pub fn len(&self) -> usize {
        self.entries.lock().expect("capability cache lock").len()
    }

    /// Whether the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Bounded cache maintenance: drop entries older than the stale budget.
    pub fn prune(&self, now: DateTime<Utc>) {
        let now = now.timestamp().max(0) as u64;
        let mut entries = self.entries.lock().expect("capability cache lock");
        entries.retain(|_, entry| {
            now.saturating_sub(entry.fetched_unix_secs) <= self.config.stale_budget.as_secs()
        });
        self.save_to_disk(&entries);
    }
}

impl Default for CapabilityCache {
    fn default() -> Self {
        Self::new(CapabilityCacheConfig::default())
    }
}

fn fingerprint_matches(cached: Option<&str>, requested: Option<&str>) -> bool {
    match (cached, requested) {
        (Some(left), Some(right)) => left == right,
        (None, None) => true,
        // A caller that did not provide a fingerprint cannot invalidate a
        // cached runtime fact, so only model-scoped facts stay usable.
        _ => false,
    }
}

/// Default persistent cache path under a workspace data directory.
pub fn default_cache_path(data_dir: &Path) -> PathBuf {
    data_dir.join("capability-cache.json")
}

/// Current unix timestamp as a DateTime, kept for callers that only have
/// SystemTime.
pub fn system_time_to_utc(time: SystemTime) -> DateTime<Utc> {
    DateTime::<Utc>::from(time)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::capability::resolver::resolve_capabilities;
    use crate::llm::capability::types::{
        CapabilityEvidence, CapabilityOverrides, CapabilityScope, CapabilitySource,
        EvidenceConfidence,
    };

    fn result_with(scope: CapabilityScope) -> CapabilityDiscoveryResult {
        let facts = vec![CapabilityEvidence {
            capability: "context.total_max".to_string(),
            value: 8192.into(),
            raw_value: None,
            source: CapabilitySource::new("test", "test"),
            scope,
            confidence: EvidenceConfidence::Advertised,
            observed_at: Some(Utc::now()),
            stale: false,
        }];
        CapabilityDiscoveryResult {
            models: vec![resolve_capabilities(
                "m",
                "p",
                &facts,
                &CapabilityOverrides::default(),
            )],
            ..Default::default()
        }
    }

    #[test]
    fn model_ttl_and_runtime_ttl_are_independent() {
        let config = CapabilityCacheConfig {
            model_ttl: Duration::from_secs(1000),
            runtime_ttl: Duration::from_secs(10),
            ..Default::default()
        };
        let cache = CapabilityCache::new(config);
        let start = Utc::now();
        cache.insert("model", result_with(CapabilityScope::Model), None, start);
        cache.insert(
            "runtime",
            result_with(CapabilityScope::RuntimeInstance),
            Some("fp1".to_string()),
            start,
        );
        let later = start + chrono::Duration::seconds(60);
        assert!(cache.lookup("model", None, later).unwrap().fresh);
        let runtime = cache.lookup("runtime", Some("fp1"), later).unwrap();
        assert!(!runtime.fresh);
        assert!(runtime.result.stale, "expired runtime fact is marked stale");
        assert!(cache.lookup("runtime", Some("fp1"), start).unwrap().fresh);
        assert!(
            !cache.lookup("runtime", Some("fp2"), start).unwrap().fresh,
            "deployment fingerprint change invalidates runtime facts"
        );
    }

    #[test]
    fn restored_persisted_entry_does_not_make_runtime_facts_fresh() {
        let dir = std::env::temp_dir().join(format!(
            "bsh-cap-cache-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let path = dir.join("cache.json");
        let start = Utc::now();
        {
            let cache = CapabilityCache::persistent(&path, CapabilityCacheConfig::default());
            cache.insert(
                "runtime",
                result_with(CapabilityScope::RuntimeInstance),
                Some("fp".to_string()),
                start,
            );
            cache.insert("model", result_with(CapabilityScope::Model), None, start);
        }
        let restored = CapabilityCache::persistent(&path, CapabilityCacheConfig::default());
        assert!(!restored.lookup("runtime", Some("fp"), start).unwrap().fresh);
        assert!(restored.lookup("model", None, start).unwrap().fresh);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn stale_while_error_returns_last_known_good_within_budget() {
        let config = CapabilityCacheConfig {
            model_ttl: Duration::from_secs(1),
            stale_budget: Duration::from_secs(100),
            ..Default::default()
        };
        let cache = CapabilityCache::new(config);
        let start = Utc::now();
        cache.insert("key", result_with(CapabilityScope::Model), None, start);
        let later = start + chrono::Duration::seconds(50);
        let stale = cache.lookup_last_known_good("key", None, later).unwrap();
        assert!(!stale.fresh);
        assert!(stale.result.stale);
        assert!(
            cache
                .lookup_last_known_good("key", None, start + chrono::Duration::seconds(200))
                .is_none()
        );
    }

    #[test]
    fn cache_eviction_and_clear_are_bounded() {
        let cache = CapabilityCache::new(CapabilityCacheConfig::default());
        let now = Utc::now();
        cache.insert("a", result_with(CapabilityScope::Model), None, now);
        assert_eq!(cache.len(), 1);
        cache.clear();
        assert!(cache.is_empty());
        cache.insert("old", result_with(CapabilityScope::Model), None, now);
        cache.prune(now + chrono::Duration::days(40));
        assert!(cache.is_empty());
    }
}
