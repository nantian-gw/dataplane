use ntgw_ir::{SecretMaterial, Snapshot};

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(super) enum AuthSecretLookupError {
    EmptyRef,
    InvalidRef,
    NotFound,
    MissingNamespace,
}

impl AuthSecretLookupError {
    pub(super) fn message(self) -> &'static str {
        match self {
            Self::EmptyRef => "auth secret reference is empty",
            Self::InvalidRef => "auth secret reference is invalid",
            Self::NotFound => "auth secret was not found",
            Self::MissingNamespace => "auth secret lookup requires a policy namespace",
        }
    }
}

/// Resolve an auth secret reference. SecurityPolicy secret references are single
/// names scoped to the policy namespace; cross-namespace references such as
/// `<namespace>/<name>` are rejected, and a lookup without policy namespace
/// context fails closed.
pub(super) fn resolve_auth_secret<'a>(
    snapshot: &'a Snapshot,
    policy_namespace: &str,
    secret_ref: &str,
) -> Result<&'a SecretMaterial, AuthSecretLookupError> {
    let secret_ref = secret_ref.trim();
    if secret_ref.is_empty() {
        return Err(AuthSecretLookupError::EmptyRef);
    }
    if secret_ref.contains('/') {
        return Err(AuthSecretLookupError::InvalidRef);
    }

    let policy_namespace = policy_namespace.trim();
    if policy_namespace.is_empty() {
        return Err(AuthSecretLookupError::MissingNamespace);
    }
    snapshot
        .secret_material(policy_namespace, secret_ref)
        .ok_or(AuthSecretLookupError::NotFound)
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
    }

    #[test]
    fn rejects_cross_namespace_secret_refs() {
        let snapshot = Snapshot {
            secrets: vec![secret("team-b", "session-key", "key-b")],
            ..Snapshot::default()
        };

        assert_eq!(
            resolve_auth_secret(&snapshot, "team-a", "team-b/session-key").unwrap_err(),
            AuthSecretLookupError::InvalidRef
        );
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
    fn rejects_lookup_without_policy_namespace_context() {
        let snapshot = Snapshot {
            secrets: vec![secret("team-a", "session-key", "key-a")],
            ..Snapshot::default()
        };

        assert_eq!(
            resolve_auth_secret(&snapshot, "", "session-key").unwrap_err(),
            AuthSecretLookupError::MissingNamespace
        );
        assert_eq!(
            resolve_auth_secret(&snapshot, "  ", "session-key").unwrap_err(),
            AuthSecretLookupError::MissingNamespace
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
        assert_eq!(
            resolve_auth_secret(&snapshot, "team-a", "a/b/c").unwrap_err(),
            AuthSecretLookupError::InvalidRef
        );
    }
}
