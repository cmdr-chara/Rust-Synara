use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use sha2::{Digest, Sha256};

use crate::attachments_http::ManagedAttachmentPrincipal;


pub(crate) struct RemoteAttachmentScope {
    pub(crate) environment_id: String,
    pub(crate) root_fingerprint: String,
    pub(crate) user_id: String,
    pub(crate) device_jkt: String,
    pub(crate) trust_generation: u64,
}

fn bindings() -> &'static Mutex<HashMap<String, String>> {
    static BINDINGS: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    BINDINGS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn remote_device_digest(scope: &RemoteAttachmentScope) -> String {
    let serialized = serde_json::json!([
        scope.environment_id.as_str(),
        scope.root_fingerprint.as_str(),
        scope.user_id.as_str(),
        scope.device_jkt.as_str(),
        scope.trust_generation,
    ])
    .to_string();
    let direct = Sha256::digest(serialized.as_bytes());
    direct.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) struct RemoteAttachmentBinding {
    session_id: String,
    owner_id: String,
}

impl RemoteAttachmentBinding {
    pub(crate) fn owner_id(&self) -> &str {
        &self.owner_id
    }
}

impl Drop for RemoteAttachmentBinding {
    fn drop(&mut self) {
        let mut current = bindings()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if current.get(&self.session_id).map(String::as_str) == Some(self.owner_id.as_str()) {
            current.remove(&self.session_id);
        }
    }
}

pub(crate) fn bind_remote_attachment_session(
    session_id: &str,
    scope: RemoteAttachmentScope,
) -> RemoteAttachmentBinding {
    let owner_id = format!("remote-device:{}", remote_device_digest(&scope));
    bindings()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(session_id.to_string(), owner_id.clone());
    RemoteAttachmentBinding {
        session_id: session_id.to_string(),
        owner_id,
    }
}

pub(crate) fn attachment_principal_for_session(session_id: &str) -> ManagedAttachmentPrincipal {
    let mapped = bindings()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(session_id)
        .cloned();
    let owner_id = mapped.unwrap_or_else(|| session_id.to_string());
    ManagedAttachmentPrincipal::session(owner_id)
}

pub(crate) struct BoundRemoteLease {
    session_id: String,
    token: String,
    binding: Option<RemoteAttachmentBinding>,
}

impl BoundRemoteLease {
    pub(crate) fn session_id(&self) -> &str {
        &self.session_id
    }

    pub(crate) fn token(&self) -> &str {
        &self.token
    }

    pub(crate) fn principal(&self) -> ManagedAttachmentPrincipal {
        attachment_principal_for_session(&self.session_id)
    }
}

impl Drop for BoundRemoteLease {
    fn drop(&mut self) {
        drop(self.binding.take());
        crate::auth_http::revoke_remote_lease(&self.session_id);
    }
}

pub(crate) fn issue_bound_remote_lease(
    subject: &str,
    ttl_ms: u64,
    label: &str,
    scope: RemoteAttachmentScope,
) -> Option<BoundRemoteLease> {
    let lease = crate::auth_http::issue_remote_lease(subject, ttl_ms, label)?;
    let binding = bind_remote_attachment_session(&lease.session_id, scope);
    Some(BoundRemoteLease {
        session_id: lease.session_id,
        token: lease.token,
        binding: Some(binding),
    })
}

pub(crate) fn remaining_credential_ttl_ms(expires_at_seconds: u64, floor_ms: u64) -> u64 {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    expires_at_seconds
        .saturating_mul(1000)
        .saturating_sub(now_ms)
        .max(floor_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_scope() -> RemoteAttachmentScope {
        RemoteAttachmentScope {
            environment_id: "env-1".to_string(),
            root_fingerprint: "root-fp".to_string(),
            user_id: "user-1".to_string(),
            device_jkt: "device-jkt".to_string(),
            trust_generation: 3,
        }
    }

    fn test_session(prefix: &str) -> String {
        format!("{prefix}-{}", crate::orchestration_engine::uuid_v4())
    }

    #[test]
    fn digest_matches_upstream_scope_array() {
        assert_eq!(
            remote_device_digest(&sample_scope()),
            "b0a9b46d4800d8a99ff373f0e49ea89f284b334c620b436c6cd2ac7719c3b466"
        );
    }

    #[test]
    fn every_scope_field_changes_the_digest() {
        let base = remote_device_digest(&sample_scope());
        let mut environment = sample_scope();
        environment.environment_id = "env-2".to_string();
        let mut root = sample_scope();
        root.root_fingerprint = "root-other".to_string();
        let mut user = sample_scope();
        user.user_id = "user-2".to_string();
        let mut device = sample_scope();
        device.device_jkt = "device-other".to_string();
        let mut trust = sample_scope();
        trust.trust_generation = 4;
        for changed in [
            remote_device_digest(&environment),
            remote_device_digest(&root),
            remote_device_digest(&user),
            remote_device_digest(&device),
            remote_device_digest(&trust),
        ] {
            assert_ne!(changed, base);
        }
    }

    #[test]
    fn binding_maps_lease_session_and_unbinds_on_drop() {
        let session_id = test_session("attachment-lease");
        let scope = sample_scope();
        let expected_owner = format!("remote-device:{}", remote_device_digest(&scope));
        let guard = bind_remote_attachment_session(&session_id, scope);
        assert_eq!(guard.owner_id(), expected_owner);
        assert_eq!(
            attachment_principal_for_session(&session_id),
            ManagedAttachmentPrincipal::session(expected_owner)
        );
        drop(guard);
        assert_eq!(
            attachment_principal_for_session(&session_id),
            ManagedAttachmentPrincipal::session(session_id)
        );
    }

    #[test]
    fn unbound_authenticated_session_maps_to_its_session_id() {
        let session_id = test_session("ordinary-session");
        assert_eq!(
            attachment_principal_for_session(&session_id),
            ManagedAttachmentPrincipal::session(session_id)
        );
    }

    #[test]
    fn stale_guard_does_not_unbind_a_rebound_lease() {
        let session_id = test_session("reused-lease");
        let first = bind_remote_attachment_session(&session_id, sample_scope());
        let mut other = sample_scope();
        other.device_jkt = "device-other".to_string();
        let expected_other = format!("remote-device:{}", remote_device_digest(&other));
        let second = bind_remote_attachment_session(&session_id, other);
        drop(first);
        assert_eq!(
            attachment_principal_for_session(&session_id),
            ManagedAttachmentPrincipal::session(expected_other)
        );
        drop(second);
        assert_eq!(
            attachment_principal_for_session(&session_id),
            ManagedAttachmentPrincipal::session(session_id)
        );
    }

    #[test]
    fn remaining_ttl_respects_floor_and_credential_expiry() {
        assert_eq!(remaining_credential_ttl_ms(0, 1000), 1000);
        let now_seconds = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        let ttl = remaining_credential_ttl_ms(now_seconds + 30, 1000);
        assert!(ttl > 28_000 && ttl <= 31_000);
    }
}
