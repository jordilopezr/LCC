//! Which account the gcloud children LCC starts run as.
//!
//! Every gcloud call that acts on Google Cloud resources (tunnels, SSH,
//! instances, snapshots) takes its identity from here, so none of them runs
//! as a different person from the one LCC shows. Calls that manage gcloud's
//! own accounts (`auth list`, `config set account`, `auth login`) and the
//! gcloud auth engine's token do not: there the CLI's account is the point.

/// Which account a gcloud child process runs as.
///
/// Under the native auth engine LCC lists projects and instances with its own
/// session's token, while a gcloud child left alone runs as whatever account
/// the CLI has active. When the two differ, the tunnel fails with
/// `Required 'compute.instances.get' permission` and reads like a bug in LCC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GcloudIdentity {
    /// LCC's native session, forced with `--account`.
    NativeSession(String),
    /// Whatever account the CLI has active.
    CliActive,
}

impl GcloudIdentity {
    /// The identity for a gcloud child started now. Reads the account index
    /// file only; no keyring call.
    pub(crate) fn current() -> GcloudIdentity {
        gcloud_identity(crate::oauth::auth_engine(), crate::token_store::active_account())
    }

    /// As a command-line flag, for a command line LCC builds itself.
    pub(crate) fn account_arg(&self) -> Option<String> {
        match self {
            GcloudIdentity::NativeSession(email) => Some(format!("--account={}", email)),
            GcloudIdentity::CliActive => None,
        }
    }

    /// As the environment variable gcloud reads its `core/account` from:
    /// for `Command::envs`, which takes the `Option` as zero or one pair.
    /// Same effect as the flag, without touching each call's arguments.
    pub(crate) fn account_env(&self) -> Option<(&'static str, String)> {
        match self {
            GcloudIdentity::NativeSession(email) => Some(("CLOUDSDK_CORE_ACCOUNT", email.clone())),
            GcloudIdentity::CliActive => None,
        }
    }
}

/// For log lines: which identity, never the address. The log ends up pasted
/// into reports and conversations.
impl std::fmt::Display for GcloudIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            GcloudIdentity::NativeSession(_) => "LCC's native session (--account)",
            GcloudIdentity::CliActive => "gcloud CLI's active account",
        })
    }
}

/// The identity a gcloud child must run as to be the same one LCC is using.
///
/// - **gcloud auth engine**: the CLI's active account *is* LCC's identity, so
///   nothing is forced — forcing would create the mismatch, not remove it.
/// - **native engine with an active account**: `--account=<that account>`.
/// - **native engine with no active account**: nothing to force; an empty or
///   made-up `--account` would be an identity LCC never chose.
///
/// The native account need not be one the CLI holds credentials for. Then
/// gcloud refuses with its own message naming the account and telling the
/// user to `gcloud auth login`. That is deliberate: a clear refusal beats
/// silently running as a different person, whose 403 looks like a bug in LCC
/// — or whose access succeeds, and is audited, under the wrong name.
pub(crate) fn gcloud_identity(auth: crate::oauth::AuthEngine, native_active: Option<String>) -> GcloudIdentity {
    match (auth, native_active) {
        (crate::oauth::AuthEngine::Native, Some(email)) if !email.trim().is_empty() => {
            GcloudIdentity::NativeSession(email.trim().to_string())
        }
        _ => GcloudIdentity::CliActive,
    }
}

#[cfg(test)]
mod tests {
    use super::{gcloud_identity, GcloudIdentity};
    use crate::oauth::AuthEngine;

    #[test]
    fn a_native_session_sets_the_account_gcloud_reads() {
        let id = gcloud_identity(AuthEngine::Native, Some("jane@corp.example".to_string()));
        assert_eq!(id.account_env(), Some(("CLOUDSDK_CORE_ACCOUNT", "jane@corp.example".to_string())));
        assert_eq!(id.account_arg().as_deref(), Some("--account=jane@corp.example"));
    }

    /// Source-level guard. The identity used to be forced on the tunnel and
    /// the SSH forward only, while the menu's SSH and every snapshot call ran
    /// as the CLI's active account: the same 403, or worse, success audited
    /// under someone else's name. A gcloud call written later without it is
    /// how that comes back.
    ///
    /// Every `Command::new(gcloud_bin)` outside the tests sets the account,
    /// unless it manages gcloud's own accounts or names one explicitly.
    #[test]
    fn every_gcloud_resource_call_carries_the_account() {
        const OWN_ACCOUNTS: &[&str] = &["\"auth\"", "\"config\"", "\"--account\""];
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut offenders = Vec::new();
        let mut seen = 0;
        for name in ["gcloud.rs", "snapshots.rs", "gcp_rest_client.rs"] {
            let text = std::fs::read_to_string(root.join(name)).unwrap();
            let lines: Vec<&str> = text.lines().collect();
            for (n, line) in lines.iter().enumerate() {
                if line.trim() == "#[cfg(test)]"
                    && lines.get(n + 1).is_some_and(|next| next.trim_start().starts_with("mod "))
                {
                    break;
                }
                if !line.contains("Command::new(gcloud_bin)") {
                    continue;
                }
                seen += 1;
                let call = lines[n..lines.len().min(n + 8)].join("\n");
                let carries = call.contains("account_env()");
                let exempt = OWN_ACCOUNTS.iter().any(|arg| call.contains(arg));
                if !carries && !exempt {
                    offenders.push(format!("{}:{}", name, n + 1));
                }
            }
        }
        assert!(seen >= 15, "found only {} gcloud calls: has the code moved?", seen);
        assert!(offenders.is_empty(), "gcloud call without LCC's account at:\n{}", offenders.join("\n"));
    }

    #[test]
    fn the_cli_account_is_left_alone() {
        let id = gcloud_identity(AuthEngine::Gcloud, Some("jane@corp.example".to_string()));
        assert_eq!(id, GcloudIdentity::CliActive);
        assert_eq!(id.account_env(), None);
        assert_eq!(id.account_arg(), None);
    }
}
