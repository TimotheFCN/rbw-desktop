use std::time::{Duration, SystemTime};

use crate::Error;

/// An account is an rbw profile on this computer, the `RBW_PROFILE` the
/// command line uses too. The default profile, used when `RBW_PROFILE` is
/// unset, has the empty name.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AccountId(String);

impl AccountId {
    pub fn new(profile: impl Into<String>) -> Self {
        Self(profile.into())
    }

    /// The value of `RBW_PROFILE` for this account.
    pub fn profile(&self) -> &str {
        &self.0
    }

    pub fn is_default(&self) -> bool {
        self.0.is_empty()
    }

    /// The profile for a new account: its email, as a name that suits a
    /// folder and a service name, made unique among the taken ones.
    pub fn for_email(email: &str, taken: impl Fn(&str) -> bool) -> Self {
        let mut base = String::new();
        for c in email.to_lowercase().chars() {
            if c.is_ascii_alphanumeric() {
                base.push(c);
            } else if !base.is_empty() && !base.ends_with('-') {
                base.push('-');
            }
        }
        let base = match base.trim_end_matches('-') {
            "" => "account",
            base => base,
        };
        let mut name = base.to_string();
        let mut n = 2;
        while taken(&name) {
            name = format!("{base}-{n}");
            n += 1;
        }
        Self(name)
    }
}

impl std::fmt::Display for AccountId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_default() {
            f.write_str("(default)")
        } else {
            f.write_str(&self.0)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Server {
    BitwardenCom,
    BitwardenEu,
    /// A self-hosted Bitwarden or Vaultwarden server, by its web vault
    /// address, such as `https://vault.example.com`.
    SelfHosted(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockState {
    /// The profile exists but has no signed-in account: it needs
    /// [`Backend::sign_in`](crate::Backend::sign_in).
    SignedOut,
    Locked,
    Unlocked,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    pub id: AccountId,
    /// `None` for a profile whose configuration has no email yet.
    pub email: Option<String>,
    pub server: Server,
    pub state: LockState,
    /// Whether Touch ID can unlock the account now. It can once Touch ID
    /// unlock is on and the account was unlocked with its password since
    /// the agent started.
    pub touch_id_ready: bool,
    /// When the local copy of the vault last synced with the server. It
    /// changes on every sync, also the background syncs of the agent, so it
    /// tells when to reload the items.
    pub last_sync: Option<SystemTime>,
    /// Why the last sync failed; `None` once one succeeded, or for an rbw
    /// that doesn't say. The items are then as of `last_sync`. It says
    /// nothing about whether the account is signed in, which `state` does:
    /// a server can refuse a sync while the login stays.
    pub sync_error: Option<Error>,
}

/// A two-step login method, as the server offers them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TwoStepMethod {
    Authenticator,
    Email,
    YubiKey,
}

/// The code that finishes a sign-in after
/// [`Error::TwoStepRequired`](crate::Error::TwoStepRequired) or
/// [`Error::NewDeviceCodeRequired`](crate::Error::NewDeviceCodeRequired).
/// Its `Debug` leaves the code out, as a log may show it.
#[derive(Clone, PartialEq, Eq)]
pub enum LoginCode {
    TwoStep {
        method: TwoStepMethod,
        code: String,
    },
    /// The code the server emailed to verify a new device.
    NewDevice(String),
}

impl std::fmt::Debug for LoginCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TwoStep { method, code: _ } => f
                .debug_struct("TwoStep")
                .field("method", method)
                .field("code", &"[redacted]")
                .finish(),
            Self::NewDevice(_) => f.debug_tuple("NewDevice").field(&"[redacted]").finish(),
        }
    }
}

/// The settings rbw keeps for each account, shared with the command line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountSettings {
    /// How long the vault stays unlocked without being used.
    pub lock_timeout: Duration,
    /// Whether Touch ID can unlock the vault; `None` where Touch ID isn't
    /// available.
    pub touch_id: Option<bool>,
    /// Whether the SSH agent asks before each use of a key.
    pub ssh_confirm: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_codes_keep_their_code_out_of_logs() {
        let two_step = LoginCode::TwoStep {
            method: TwoStepMethod::Authenticator,
            code: "123456".into(),
        };
        let shown = format!("{two_step:?} {:?}", LoginCode::NewDevice("654321".into()));
        assert!(
            !shown.contains("123456") && !shown.contains("654321"),
            "{shown}"
        );
        assert!(
            shown.contains("Authenticator") && shown.contains("NewDevice"),
            "{shown}"
        );
    }

    #[test]
    fn profiles_for_emails() {
        let taken = |name: &str| name == "sam-example-com";
        assert_eq!(
            AccountId::for_email("Sam+Work@Example.com", taken).profile(),
            "sam-work-example-com"
        );
        assert_eq!(
            AccountId::for_email("sam@example.com", taken).profile(),
            "sam-example-com-2"
        );
        assert_eq!(AccountId::for_email("@", taken).profile(), "account");
    }
}
