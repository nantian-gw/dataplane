use ntgw_ir::{SecretMaterial, Snapshot};

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(super) enum AuthSecretLookupError {
    EmptyRef,
    InvalidRef,
    NotFound,
    Ambiguous,
}

impl AuthSecretLookupError {
    pub(super) fn message(self) -> &'static str {
        match self {
            Self::EmptyRef => "auth secret reference is empty",
            Self::InvalidRef => "auth secret reference is invalid",
            Self::NotFound => "auth secret was not found",
            Self::Ambiguous => "auth secret reference is ambiguous",
        }
    }
}

/// Resolve an auth secret reference. SecurityPolicy secret references are local
/// to the policy namespace unless written as `<namespace>/<name>`.
pub(super) fn resolve_auth_secret<'a>(
    snapshot: &'a Snapshot,
    policy_namespace: &str,
    secret_ref: &str,
) -> Result<&'a SecretMaterial, AuthSecretLookupError> {
    let secret_ref = secret_ref.trim();
    if secret_ref.is_empty() {
        return Err(AuthSecretLookupError::EmptyRef);
    }

    if let Some((namespace, name)) = secret_ref.split_once('/') {
        let namespace = namespace.trim();
        let name = name.trim();
        if namespace.is_empty() || name.is_empty() {
            return Err(AuthSecretLookupError::InvalidRef);
        }
        return snapshot
            .secret_material(namespace, name)
            .ok_or(AuthSecretLookupError::NotFound);
    }

    let policy_namespace = policy_namespace.trim();
    if !policy_namespace.is_empty() {
        return snapshot
            .secret_material(policy_namespace, secret_ref)
            .ok_or(AuthSecretLookupError::NotFound);
    }

    // Legacy snapshots without a policy namespace context: accept only an
    // unambiguous match so secrets from another namespace are never used.
    let mut matches = snapshot
        .secrets
        .iter()
        .filter(|secret| secret.name == secret_ref);
    match (matches.next(), matches.next()) {
        (Some(secret), None) => Ok(secret),
        (Some(_), Some(_)) => Err(AuthSecretLookupError::Ambiguous),
        _ => Err(AuthSecretLookupError::NotFound),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secret(namespace: &str, name: &str, key_pem: &str) -> SecretMaterial {
        SecretMaterial {
            namespace: namespace.to_string(),
            name: name.to_string(),
            key_pem: key_pem.to_string(),
            ..SecretMaterial::default()
        }
    }

    #[test]
    fn resolves_secret_in_policy_namespace_only() {
        let snapshot = Snapshot {
            secrets: vec![
                secret("team-a", "session-key", "key-a"),
                secret("team-b", "session-key", "key-b"),
            ],
            ..Snapshot::default()
        };

        let resolved = resolve_auth_secret(&snapshot, "team-a", "session-key")
            .expect("secret in policy namespace");
        assert_eq!(resolved.namespace, "team-a");
        assert_eq!(resolved.key_pem, "key-a");

        let explicit = resolve_auth_secret(&snapshot, "team-a", "team-b/session-key")
            .expect("explicit namespace/name reference");
        assert_eq!(explicit.namespace, "team-b");
        assert_eq!(explicit.key_pem, "key-b");
    }

    #[test]
    fn missing_secret_in_policy_namespace_does_not_fall_back_to_other_namespace() {
        let snapshot = Snapshot {
            secrets: vec![secret("team-b", "session-key", "key-b")],
            ..Snapshot::default()
        };

        assert_eq!(
            resolve_auth_secret(&snapshot, "team-a", "session-key").unwrap_err(),
            AuthSecretLookupError::NotFound
        );
    }

    #[test]
    fn rejects_ambiguous_lookup_without_namespace_context() {
        let snapshot = Snapshot {
            secrets: vec![
                secret("team-a", "session-key", "key-a"),
                secret("team-b", "session-key", "key-b"),
            ],
            ..Snapshot::default()
        };

        assert_eq!(
            resolve_auth_secret(&snapshot, "", "session-key").unwrap_err(),
            AuthSecretLookupError::Ambiguous
        );
    }

    #[test]
    fn rejects_empty_and_invalid_secret_refs() {
        let snapshot = Snapshot::default();

        assert_eq!(
            resolve_auth_secret(&snapshot, "team-a", "  ").unwrap_err(),
            AuthSecretLookupError::EmptyRef
        );
        assert_eq!(
            resolve_auth_secret(&snapshot, "team-a", "/session-key").unwrap_err(),
            AuthSecretLookupError::InvalidRef
        );
        assert_eq!(
            resolve_auth_secret(&snapshot, "team-a", "team-b/").unwrap_err(),
            AuthSecretLookupError::InvalidRef
        );
    }
}
