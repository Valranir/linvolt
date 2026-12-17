//! Polkit (`org.freedesktop.PolicyKit1`) authorization abstraction for `linvoltd`.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Mutex;

use linvolt_core::error::LinvoltError;
use zbus::zvariant::Value;

/// Polkit action ID for transient hardware tuning and profile switching.
pub const ACTION_APPLY: &str = "org.linvolt.apply";

/// Polkit action ID for persisting config changes or clearing crash-guard Safe Mode.
pub const ACTION_CONFIGURE: &str = "org.linvolt.configure";

const POLKIT_ALLOW_USER_INTERACTION: u32 = 1;

/// Authorizes D-Bus callers against a privilege policy (Polkit in production, mock in tests).
pub trait Authorizer: Send + Sync {
    /// Verifies that `sender` is permitted to perform `action_id`.
    fn authorize(
        &self,
        sender: Option<&str>,
        action_id: &str,
    ) -> impl Future<Output = Result<(), LinvoltError>> + Send;
}

/// In-memory [`Authorizer`] for unit tests and `--mock` / `--session-bus` development runs.
#[derive(Debug)]
pub struct MockAuthorizer {
    allow: bool,
    calls: Mutex<Vec<(Option<String>, String)>>,
}

impl MockAuthorizer {
    /// Creates an authorizer that permits every request.
    pub fn allow_all() -> Self {
        Self {
            allow: true,
            calls: Mutex::new(Vec::new()),
        }
    }

    /// Creates an authorizer that denies every request.
    pub fn deny_all() -> Self {
        Self {
            allow: false,
            calls: Mutex::new(Vec::new()),
        }
    }

    /// Returns all `(sender, action_id)` pairs checked so far.
    pub fn calls(&self) -> Vec<(Option<String>, String)> {
        self.calls.lock().expect("mock authorizer mutex").clone()
    }
}

impl Authorizer for MockAuthorizer {
    async fn authorize(&self, sender: Option<&str>, action_id: &str) -> Result<(), LinvoltError> {
        self.calls
            .lock()
            .expect("mock authorizer mutex")
            .push((sender.map(str::to_owned), action_id.to_string()));
        if self.allow {
            Ok(())
        } else {
            Err(LinvoltError::AuthorizationDenied(format!(
                "Polkit authorization denied for action '{action_id}'"
            )))
        }
    }
}

/// Polkit D-Bus authorizer calling `org.freedesktop.PolicyKit1.Authority::CheckAuthorization`.
#[derive(Debug, Clone)]
pub struct PolkitAuthorizer {
    conn: zbus::Connection,
}

impl PolkitAuthorizer {
    /// Creates a [`PolkitAuthorizer`] backed by the given D-Bus connection (system bus in production).
    pub fn new(conn: zbus::Connection) -> Self {
        Self { conn }
    }
}

pub(crate) fn format_polkit_denial(action_id: &str, is_challenge: bool) -> String {
    if is_challenge {
        format!(
            "Polkit authorization was not completed for '{action_id}'. Make sure a Polkit authentication agent (such as soteria or polkit-gnome) is running in your desktop session."
        )
    } else {
        format!("Polkit authorization denied for action '{action_id}'")
    }
}

pub(crate) fn validate_sender(sender: Option<&str>) -> Result<&str, LinvoltError> {
    match sender {
        Some(name) if !name.trim().is_empty() => Ok(name),
        _ => Err(LinvoltError::InvalidConfig(
            "missing D-Bus sender header for Polkit authorization".to_string(),
        )),
    }
}

pub(crate) fn build_polkit_subject(
    sender: &str,
) -> (&'static str, HashMap<&'static str, Value<'_>>) {
    (
        "system-bus-name",
        HashMap::from([("name", Value::from(sender))]),
    )
}

impl Authorizer for PolkitAuthorizer {
    async fn authorize(&self, sender: Option<&str>, action_id: &str) -> Result<(), LinvoltError> {
        let sender = validate_sender(sender)?;
        let subject = build_polkit_subject(sender);
        let details: HashMap<&str, &str> = HashMap::new();

        let reply = self
            .conn
            .call_method(
                Some("org.freedesktop.PolicyKit1"),
                "/org/freedesktop/PolicyKit1/Authority",
                Some("org.freedesktop.PolicyKit1.Authority"),
                "CheckAuthorization",
                &(
                    subject,
                    action_id,
                    details,
                    POLKIT_ALLOW_USER_INTERACTION,
                    "",
                ),
            )
            .await
            .map_err(|e| {
                LinvoltError::AuthorizationDenied(format!(
                    "Polkit CheckAuthorization failed for '{action_id}': {e}"
                ))
            })?;

        let (is_authorized, is_challenge, _details): (bool, bool, HashMap<String, String>) =
            reply.body().deserialize().map_err(|e| {
                LinvoltError::Parse(format!(
                    "failed to decode Polkit CheckAuthorization reply: {e}"
                ))
            })?;

        if is_authorized {
            Ok(())
        } else {
            Err(LinvoltError::AuthorizationDenied(format_polkit_denial(
                action_id,
                is_challenge,
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use zbus::zvariant::Type;

    use super::*;

    #[tokio::test]
    async fn mock_authorizer_allow_and_deny_record_calls() {
        let allow = MockAuthorizer::allow_all();
        allow
            .authorize(Some(":1.42"), ACTION_APPLY)
            .await
            .expect("allow_all should succeed");
        assert_eq!(
            allow.calls(),
            vec![(Some(":1.42".to_string()), ACTION_APPLY.to_string())]
        );

        let deny = MockAuthorizer::deny_all();
        let err = deny
            .authorize(Some(":1.99"), ACTION_CONFIGURE)
            .await
            .unwrap_err();
        assert!(matches!(err, LinvoltError::AuthorizationDenied(_)));
        let err_msg = err.to_string();
        assert!(err_msg.contains(ACTION_CONFIGURE));
        assert!(!err_msg.contains("hardware is locked"));
        assert_eq!(
            deny.calls(),
            vec![(Some(":1.99".to_string()), ACTION_CONFIGURE.to_string())]
        );
    }

    #[test]
    fn format_polkit_denial_distinguishes_missing_agent_challenge() {
        let challenge_msg = format_polkit_denial(ACTION_APPLY, true);
        assert!(challenge_msg.contains(ACTION_APPLY));
        assert!(challenge_msg.contains("Polkit authentication agent"));

        let denied_msg = format_polkit_denial(ACTION_APPLY, false);
        assert!(denied_msg.contains(ACTION_APPLY));
        assert!(!denied_msg.contains("authentication agent"));
    }

    #[tokio::test]
    async fn polkit_rejects_missing_or_empty_sender_and_uses_valid_dbus_signatures() {
        assert!(matches!(
            validate_sender(None),
            Err(LinvoltError::InvalidConfig(_))
        ));
        assert!(matches!(
            validate_sender(Some("")),
            Err(LinvoltError::InvalidConfig(_))
        ));
        assert_eq!(validate_sender(Some(":1.77")).unwrap(), ":1.77");

        let subject = build_polkit_subject(":1.77");
        assert_eq!(subject.0, "system-bus-name");
        assert_eq!(
            <(&str, HashMap<&str, Value<'_>>)>::SIGNATURE.to_string(),
            "(sa{sv})"
        );
        assert_eq!(
            <(bool, bool, HashMap<String, String>)>::SIGNATURE.to_string(),
            "(bba{ss})"
        );
    }
}
