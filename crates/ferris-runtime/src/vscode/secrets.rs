//! Extension-scoped secret storage.
//!
//! VS Code keeps secrets out of the settings file: extensions reach them
//! through `SecretStorage`, which the extension host forwards to
//! `MainThreadSecretState`. The runtime persists them per extension under the
//! runtime data root, separate from ordinary workspace storage, because
//! extensions commonly store tokens and credentials there.

use super::*;

use std::os::unix::fs::PermissionsExt;

const SECRETS_FILE: &str = "vscode-secrets.json";

/// Per-extension secret storage persisted under the runtime data root.
#[derive(Default)]
pub(super) struct SecretState {
    secrets: BTreeMap<String, BTreeMap<String, String>>,
}

impl SecretState {
    pub(super) fn load(data_root: &Path) -> Self {
        let path = data_root.join(SECRETS_FILE);
        let Ok(text) = std::fs::read_to_string(&path) else {
            return Self::default();
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            return Self::default();
        };
        let mut state = Self::default();
        for (extension, entries) in value
            .get("secrets")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            let Some(entries) = entries.as_object() else {
                continue;
            };
            let mut secrets = BTreeMap::new();
            for (key, secret) in entries {
                if let Some(secret) = secret.as_str() {
                    secrets.insert(key.clone(), secret.to_string());
                }
            }
            state.secrets.insert(extension.clone(), secrets);
        }
        state
    }

    fn save(&self, data_root: &Path) {
        let value = json!({
            "version": 1,
            "secrets": self
                .secrets
                .iter()
                .map(|(extension, secrets)| (extension.clone(), json!(secrets)))
                .collect::<Map<String, Value>>()
        });
        let Ok(text) = serde_json::to_string_pretty(&value) else {
            return;
        };
        let path = data_root.join(SECRETS_FILE);
        if std::fs::write(&path, text).is_err() {
            return;
        }
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }

    /// Answer one `MainThreadSecretState` request and report whether it wrote.
    pub(super) fn serve(&mut self, method: &str, args: &[Arg]) -> (Reply, bool) {
        let extension = match args.first() {
            Some(Arg::Json(Value::String(extension))) => extension.clone(),
            _ => return (Reply::Empty, false),
        };
        match method {
            "$getPassword" => {
                let Some(key) = args.get(1).and_then(|arg| match arg {
                    Arg::Json(Value::String(key)) => Some(key),
                    _ => None,
                }) else {
                    return (Reply::Empty, false);
                };
                let value = self
                    .secrets
                    .get(&extension)
                    .and_then(|secrets| secrets.get(key))
                    .map(|secret| Reply::Json(Value::String(secret.clone())))
                    .unwrap_or(Reply::Empty);
                (value, false)
            }
            "$setPassword" => {
                let (Some(Arg::Json(Value::String(key))), Some(Arg::Json(Value::String(value)))) =
                    (args.get(1), args.get(2))
                else {
                    return (Reply::Empty, false);
                };
                self.secrets
                    .entry(extension)
                    .or_default()
                    .insert(key.clone(), value.clone());
                (Reply::Empty, true)
            }
            "$deletePassword" => {
                let Some(Arg::Json(Value::String(key))) = args.get(1) else {
                    return (Reply::Empty, false);
                };
                let removed = self
                    .secrets
                    .get_mut(&extension)
                    .map(|secrets| secrets.remove(key).is_some())
                    .unwrap_or(false);
                (Reply::Empty, removed)
            }
            "$getKeys" => {
                let keys: Vec<Value> = self
                    .secrets
                    .get(&extension)
                    .map(|secrets| secrets.keys().map(|key| json!(key)).collect())
                    .unwrap_or_default();
                (Reply::Json(Value::Array(keys)), false)
            }
            _ => (Reply::Empty, false),
        }
    }

    /// Persist after a mutating request.
    pub(super) fn commit(&self, data_root: &Path) {
        self.save(data_root);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json_arg(value: Value) -> Arg {
        Arg::Json(value)
    }

    #[test]
    fn secrets_round_trip_through_the_data_root() {
        let root = std::env::temp_dir().join(format!("ferris-secrets-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("data root");

        let mut state = SecretState::load(&root);
        let (reply, wrote) = state.serve(
            "$setPassword",
            &[
                json_arg(json!("visualjj.visualjj")),
                json_arg(json!("token")),
                json_arg(json!("s3cr3t")),
            ],
        );
        assert_eq!(reply, Reply::Empty);
        assert!(wrote);
        state.commit(&root);

        let mode = std::fs::metadata(root.join(SECRETS_FILE))
            .expect("secrets file")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "secrets file must not be world readable");

        let mut reloaded = SecretState::load(&root);
        let (reply, _) = reloaded.serve(
            "$getPassword",
            &[
                json_arg(json!("visualjj.visualjj")),
                json_arg(json!("token")),
            ],
        );
        assert_eq!(reply, Reply::Json(json!("s3cr3t")));

        let (reply, _) = reloaded.serve("$getKeys", &[json_arg(json!("visualjj.visualjj"))]);
        assert_eq!(reply, Reply::Json(json!(["token"])));

        let (_, wrote) = reloaded.serve(
            "$deletePassword",
            &[
                json_arg(json!("visualjj.visualjj")),
                json_arg(json!("token")),
            ],
        );
        assert!(wrote);
        reloaded.commit(&root);
        let (reply, _) = reloaded.serve(
            "$getPassword",
            &[
                json_arg(json!("visualjj.visualjj")),
                json_arg(json!("token")),
            ],
        );
        assert_eq!(reply, Reply::Empty);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn secrets_are_scoped_per_extension() {
        let mut state = SecretState::default();
        let _ = state.serve(
            "$setPassword",
            &[
                json_arg(json!("a.a")),
                json_arg(json!("key")),
                json_arg(json!("one")),
            ],
        );
        let (reply, _) = state.serve(
            "$getPassword",
            &[json_arg(json!("b.b")), json_arg(json!("key"))],
        );
        assert_eq!(reply, Reply::Empty);
        let (reply, _) = state.serve("$getKeys", &[json_arg(json!("b.b"))]);
        assert_eq!(reply, Reply::Json(json!([])));
    }
}
