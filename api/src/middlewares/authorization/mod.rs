use crate::user::CurrentUser;
use anyhow::Result;
use serde::Deserialize;
use smith::utils::schema::{SafeCommandRequest, SafeCommandTx};
use std::collections::{HashMap, HashSet};
use tracing::info;

pub fn check(current_user: CurrentUser, resource: &str, action: &str) -> bool {
    let has_permission = current_user.has_permission(resource, action);
    info!(
        "{} [{}] [{}] : {}",
        current_user.user_id,
        action,
        resource,
        if has_permission {
            "OK"
        } else {
            "NOT AUTHORIZED"
        }
    );
    has_permission
}

/// Deciding what devices install is root on the fleet: smithd installs release
/// packages as root. Every package, OS image, release, distribution and
/// deployment write, and every change to a device's target release, needs it.
pub fn can_release(current_user: &CurrentUser) -> bool {
    check(current_user.clone(), "releases", "write")
}

/// The permission required to dispatch a given command. Exhaustive on purpose:
/// a new `SafeCommandTx` variant cannot be added without declaring how it is
/// gated, so dangerous commands can never slip through ungated.
pub fn required_permission(command: &SafeCommandTx) -> Permission {
    use SafeCommandTx::*;
    let action = match command {
        FreeForm { .. } => "freeform",
        OpenTunnel { .. } | CloseTunnel => "tunnel",
        DownloadOTA { .. } | CheckOTAStatus | StartOTA => "ota",
        // Root-equivalent read of the whole device filesystem. Kept separate
        // from `freeform` so it can be granted or revoked on its own, but it is
        // deliberately not part of `basic`.
        OpenFileSession { .. } | CloseFileSession { .. } => "files",
        Ping
        | Upgrade
        | Restart
        | UpdateNetwork { .. }
        | UpdateVariables { .. }
        | TestNetwork
        | ExtendedNetworkTest { .. }
        | StreamLogs { .. }
        | StopLogStream { .. }
        | RunAudit
        | GetLogs { .. }
        | ReportNMProfiles
        | WifiScan
        | ApplyNetworks { .. }
        | ReportSettings
        | ApplySettings { .. } => "basic",
        // Only ever produced by a daemon deserializing a command it doesn't
        // recognize; the api never issues it. Gated as `freeform` so that if one
        // is ever submitted it needs the most privileged action, and rejected
        // outright at the enqueue path — see `reject_unqueueable_commands`.
        Unknown => "freeform",
    };
    Permission {
        action: action.to_string(),
        resource: "commands".to_string(),
    }
}

/// Commands the generic paths (raw bundles, per device commands, recipes) must
/// refuse. `SafeCommandTx::Unknown` is a daemon-side deserialization fallback,
/// not a real command: it reaches here only if a client posts an unrecognized
/// command name, and queueing it would waste a round trip to a device that can
/// only fail it. `ApplySettings` is only sent by the settings endpoints, which
/// resolve and validate the set per device; posted raw it would skip both.
/// Returns false if the bundle contains one.
pub fn reject_unqueueable_commands(commands: &[SafeCommandRequest]) -> bool {
    !commands.iter().any(|req| {
        matches!(
            req.command,
            SafeCommandTx::Unknown | SafeCommandTx::ApplySettings { .. }
        )
    })
}

/// Returns true only if `current_user` is allowed to dispatch every command in
/// the bundle. The bundle is all-or-nothing: one disallowed command rejects the
/// whole request so partial bundles are never queued.
pub fn authorize_commands(current_user: &CurrentUser, commands: &[SafeCommandRequest]) -> bool {
    commands.iter().all(|req| {
        let permission = required_permission(&req.command);
        let allowed = current_user.has_permission(&permission.resource, &permission.action);
        if !allowed {
            info!(
                "{} [{}] [{}] : NOT AUTHORIZED",
                current_user.user_id, permission.action, permission.resource
            );
        }
        allowed
    })
}

#[derive(Debug, Deserialize)]
pub struct AuthorizationConfig {
    pub roles: HashMap<String, Role>,
}

/// Maps a user's email to the role they should hold. Parsed from the TOML
/// content of the `ACCOUNTS_CONFIG` env var (injected from a version-controlled
/// file at deploy time) and reconciled into the database on startup, so the
/// config — not the database — is the source of truth for who holds an elevated
/// role. Absent `ACCOUNTS_CONFIG`, the feature is off.
#[derive(Debug, Deserialize, Default)]
pub struct AccountsConfig {
    #[serde(default)]
    pub accounts: HashMap<String, String>,
}

impl AccountsConfig {
    pub fn new(config: &str) -> Result<Self> {
        let parsed: AccountsConfig = toml::from_str(config)?;
        // Emails are normalized (lowercased, whitespace-trimmed) when users are
        // created/updated (see `CurrentUser::create`/`update_email`), so normalize
        // the config keys the same way. This keeps reconciliation matching robust
        // and collapses any case-duplicate keys into one entry (last wins).
        let accounts = parsed
            .accounts
            .into_iter()
            .map(|(email, role)| (email.trim().to_lowercase(), role))
            .collect();
        Ok(AccountsConfig { accounts })
    }

    /// Auth0 machine-to-machine clients have no email, so they are listed by
    /// their token subject, `<client_id>@clients`. Such keys must never match a
    /// user by email: anyone could sign up with an address shaped like one.
    pub fn is_machine_client(key: &str) -> bool {
        key.ends_with("@clients")
    }

    /// The role listed for a machine-to-machine token's subject, if any.
    pub fn machine_client_role(&self, sub: &str) -> Option<&str> {
        let sub = sub.trim().to_lowercase();
        if !Self::is_machine_client(&sub) {
            return None;
        }
        self.accounts.get(&sub).map(String::as_str)
    }

    /// (email, role) pairs whose role is not defined in `authorization`. Used at
    /// startup to surface typos: an undefined role grants no permissions, so it
    /// is skipped during reconciliation rather than assigned.
    pub fn unknown_roles<'a>(
        &'a self,
        authorization: &AuthorizationConfig,
    ) -> Vec<(&'a str, &'a str)> {
        self.accounts
            .iter()
            .filter(|(_, role)| !authorization.roles.contains_key(role.as_str()))
            .map(|(email, role)| (email.as_str(), role.as_str()))
            .collect()
    }
}

#[derive(Debug, Deserialize)]
pub struct Role {
    pub description: String,
    pub inherits: Vec<String>,
    pub permissions: Vec<Permission>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct Permission {
    pub action: String,
    pub resource: String,
}

impl AuthorizationConfig {
    pub fn new(config: &str) -> Result<Self> {
        let config: AuthorizationConfig = toml::from_str(config)?;
        Ok(config)
    }

    /// All permissions granted by a role, including those of the roles it
    /// inherits (resolved transitively). Unknown or cyclic `inherits` entries
    /// are skipped rather than erroring, so a typo can't lock everyone out.
    pub fn permissions_for_role(&self, role_name: &str) -> Vec<Permission> {
        let mut permissions = Vec::new();
        let mut visited = HashSet::new();
        self.collect_permissions(role_name, &mut permissions, &mut visited);
        permissions
    }

    fn collect_permissions(
        &self,
        role_name: &str,
        permissions: &mut Vec<Permission>,
        visited: &mut HashSet<String>,
    ) {
        if !visited.insert(role_name.to_string()) {
            return;
        }
        if let Some(role) = self.roles.get(role_name) {
            permissions.extend(role.permissions.iter().cloned());
            for parent in &role.inherits {
                self.collect_permissions(parent, permissions, visited);
            }
        }
    }
}

impl std::fmt::Display for AuthorizationConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "AUTHORIZATION CONFIGURATION")?;
        writeln!(f, "==========================")?;

        if self.roles.is_empty() {
            return writeln!(f, "No roles defined.");
        }

        for (role_name, role) in &self.roles {
            writeln!(f, "\nROLE: {}", role_name)?;
            writeln!(f, "  Description: {}", role.description)?;

            // Print inherited roles
            if role.inherits.is_empty() {
                writeln!(f, "  Inherits: None")?;
            } else {
                writeln!(f, "  Inherits:")?;
                for inherited in &role.inherits {
                    writeln!(f, "    - {}", inherited)?;
                }
            }

            // Print permissions
            if role.permissions.is_empty() {
                writeln!(f, "  Permissions: None")?;
            } else {
                writeln!(f, "  Permissions:")?;

                // Calculate max action length for this role's permissions for alignment
                let max_action_length = role
                    .permissions
                    .iter()
                    .map(|p| p.action.len())
                    .max()
                    .unwrap_or(0);

                for permission in &role.permissions {
                    writeln!(
                        f,
                        "    - {:<width$} on {}",
                        permission.action,
                        permission.resource,
                        width = max_action_length
                    )?;
                }
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(command: SafeCommandTx) -> SafeCommandRequest {
        SafeCommandRequest {
            id: 0,
            command,
            continue_on_error: false,
        }
    }

    #[test]
    fn only_admin_can_release() -> Result<()> {
        let roles = AuthorizationConfig::new(include_str!("../../../roles.toml"))?;
        assert!(!can_release(&CurrentUser::with_role(&roles, "default")));
        assert!(can_release(&CurrentUser::with_role(&roles, "admin")));
        assert!(!can_release(&CurrentUser::with_role(
            &roles,
            "no-such-role"
        )));
        Ok(())
    }

    #[test]
    fn machine_client_role_only_matches_client_subjects() -> Result<()> {
        let accounts = AccountsConfig::new(
            r#"
            [accounts]
            "AbC123@clients" = "admin"
            "person@example.com" = "admin"
            "#,
        )?;
        assert_eq!(
            accounts.machine_client_role("AbC123@clients"),
            Some("admin")
        );
        assert_eq!(accounts.machine_client_role("other@clients"), None);
        // A human subject or email never resolves through the machine path.
        assert_eq!(accounts.machine_client_role("person@example.com"), None);
        assert!(AccountsConfig::is_machine_client("abc123@clients"));
        assert!(!AccountsConfig::is_machine_client("person@example.com"));
        Ok(())
    }

    #[test]
    fn generic_paths_refuse_unknown_and_raw_apply_settings() {
        assert!(reject_unqueueable_commands(&[request(SafeCommandTx::Ping)]));
        assert!(!reject_unqueueable_commands(&[
            request(SafeCommandTx::Ping),
            request(SafeCommandTx::Unknown),
        ]));
        assert!(!reject_unqueueable_commands(&[request(
            SafeCommandTx::ApplySettings {
                version: 1,
                settings: Default::default(),
            }
        )]));
    }
}
