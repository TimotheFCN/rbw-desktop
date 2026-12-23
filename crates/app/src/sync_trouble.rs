//! A vault that stopped syncing: when it is worth saying, how the sidebar
//! and Settings say it, and when the app tries another sync by itself.

use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime};

use rbw_desktop_core::{Account, AccountId, Error, LockState};

use crate::backend;

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// What people are told of a vault that stopped syncing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncTrouble {
    pub title: String,
    /// Without the server's own words: nobody asked for this sync, and the
    /// places that say it are narrow. Sync Now says them when it fails.
    pub reason: &'static str,
}

impl SyncTrouble {
    /// The trouble of an account whose last sync failed, once it matters.
    ///
    /// rbw syncs every hour, so most failures, such as a laptop without a
    /// network, are over with the next sync and cost nothing meanwhile:
    /// they are worth saying once the items shown are a day old.
    ///
    /// Whether the account is signed in comes from its state alone. One
    /// whose login the server ended is signed out, and has a sign-in to
    /// show instead. While it is signed in, a sync refused as if it weren't
    /// ([`Error::NotSignedIn`]) is a failure like the others: the next may
    /// well succeed, and signing out would only lose the vault kept here.
    pub fn of(account: &Account, now: SystemTime) -> Option<Self> {
        let error = account.sync_error.as_ref()?;
        if account.state == LockState::SignedOut {
            return None;
        }
        // A clock set back since makes no day.
        let age = account
            .last_sync
            .map(|synced| now.duration_since(synced).unwrap_or_default());
        if age.is_some_and(|age| age < DAY) {
            return None;
        }
        Some(Self {
            // Short enough for one line of the sidebar.
            title: match age.map(|age| age.as_secs() / DAY.as_secs()) {
                None => "Not synced yet".into(),
                Some(1) => "Synced a day ago".into(),
                Some(days) => format!("Synced {days} days ago"),
            },
            reason: match error {
                // The others are about an item, or about a call of the app.
                Error::Offline | Error::WrongServer | Error::Server { .. } => {
                    backend::describe(error)
                }
                Error::NotSignedIn | Error::ReadOnly => backend::describe(&Error::Server {
                    message: error.to_string(),
                    reason: None,
                }),
                error => backend::describe(&Error::Other(error.to_string())),
            },
        })
    }
}

/// When the app syncs the accounts in trouble again by itself, as rbw may
/// not for an hour. Shared by every view of an account, so that showing
/// another account and coming back starts no sync.
#[derive(Default)]
pub struct SyncRetries(HashMap<AccountId, Retry>);

struct Retry {
    /// When the next try is due.
    next: Instant,
    /// Whether there was one since the trouble began. Until then, the
    /// failure may be from before the network came back.
    tried: bool,
}

impl SyncRetries {
    /// Time for a computer that just woke to find its network.
    const FIRST: Duration = Duration::from_secs(30);
    const AGAIN: Duration = Duration::from_secs(5 * 60);

    /// Whether to try now to sync an account in trouble.
    pub fn due(&mut self, account: &AccountId, now: Instant) -> bool {
        let retry = self.0.entry(account.clone()).or_insert_with(|| Retry {
            next: now + Self::FIRST,
            tried: false,
        });
        now >= retry.next
    }

    /// Notes a sync that starts, the person's too: the next try waits.
    pub fn trying(&mut self, account: &AccountId, now: Instant) {
        let retry = Retry {
            next: now + Self::AGAIN,
            tried: true,
        };
        self.0.insert(account.clone(), retry);
    }

    pub fn tried(&self, account: &AccountId) -> bool {
        self.0.get(account).is_some_and(|retry| retry.tried)
    }

    /// Forgets an account that is in no trouble any more.
    pub fn over(&mut self, account: &AccountId) {
        self.0.remove(account);
    }
}

#[cfg(test)]
mod tests {
    use rbw_desktop_core::{AccountId, Server};

    use super::*;

    const HOUR: Duration = Duration::from_secs(60 * 60);

    /// What is said of an account that synced `age` ago.
    fn after(age: Duration, error: Option<Error>, state: LockState) -> Option<SyncTrouble> {
        let now = SystemTime::now();
        let account = Account {
            id: AccountId::default(),
            email: None,
            server: Server::BitwardenCom,
            state,
            touch_id_ready: false,
            last_sync: Some(now - age),
            sync_error: error,
        };
        SyncTrouble::of(&account, now)
    }

    fn title(age: Duration) -> Option<String> {
        after(age, Some(Error::Offline), LockState::Unlocked).map(|trouble| trouble.title)
    }

    #[test]
    fn a_failure_the_next_sync_can_mend_is_said_after_a_day() {
        assert_eq!(title(HOUR), None);
        assert_eq!(title(DAY - HOUR), None);
        assert_eq!(title(DAY).as_deref(), Some("Synced a day ago"));
        assert_eq!(title(DAY * 3 + HOUR).as_deref(), Some("Synced 3 days ago"));
    }

    #[test]
    fn a_vault_that_syncs_is_never_in_trouble() {
        // as for an rbw that doesn't say why a sync failed
        assert_eq!(after(DAY * 30, None, LockState::Unlocked), None);
    }

    #[test]
    fn a_refused_sync_of_a_signed_in_account_is_like_any_other() {
        let refused = |age, state| after(age, Some(Error::NotSignedIn), state);
        for state in [LockState::Locked, LockState::Unlocked] {
            assert_eq!(refused(HOUR, state), None);
            let trouble = refused(DAY * 2, state).unwrap();
            assert_eq!(trouble.title, "Synced 2 days ago");
            assert_eq!(trouble.reason, "The server refused the request.");
        }
    }

    #[test]
    fn the_state_says_whether_the_account_is_signed_in() {
        for error in [Error::NotSignedIn, Error::Offline] {
            assert_eq!(after(DAY * 3, Some(error), LockState::SignedOut), None);
        }
    }

    #[test]
    fn a_vault_that_never_synced_or_from_the_future() {
        let now = SystemTime::now();
        let mut account = Account {
            id: AccountId::default(),
            email: None,
            server: Server::BitwardenCom,
            state: LockState::Unlocked,
            touch_id_ready: false,
            last_sync: None,
            sync_error: Some(Error::Offline),
        };
        assert_eq!(
            SyncTrouble::of(&account, now).unwrap().title,
            "Not synced yet"
        );
        account.last_sync = Some(now + DAY * 2);
        assert_eq!(SyncTrouble::of(&account, now), None);
    }

    #[test]
    fn reasons_are_about_syncing() {
        let reason = |error| after(DAY, Some(error), LockState::Unlocked).unwrap().reason;
        let generic = reason(Error::Other("x".into()));
        assert_ne!(reason(Error::Offline), generic);
        assert_ne!(reason(Error::WrongServer), generic);
        // the server refused, not an item that can't be changed
        assert_eq!(
            reason(Error::ReadOnly),
            reason(Error::Server {
                message: "x".into(),
                reason: None
            })
        );
        assert_eq!(reason(Error::NotFound), generic);
        assert_eq!(reason(Error::Conflict), generic);
    }

    #[test]
    fn the_app_tries_again_after_a_while_then_now_and_then() {
        let mut retries = SyncRetries::default();
        let account = AccountId::default();
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        assert!(!retries.due(&account, start) && !retries.tried(&account));
        assert!(!retries.due(&account, after(29)));
        assert!(retries.due(&account, after(30)));

        retries.trying(&account, after(30));
        assert!(retries.tried(&account));
        assert!(!retries.due(&account, after(30 + 299)));
        // as long as it lasts
        assert!(retries.due(&account, after(30 + 300)));
        retries.trying(&account, after(330));
        assert!(!retries.due(&account, after(331)));
        assert!(retries.due(&account, after(630)));

        // trouble that comes back later starts over
        retries.over(&account);
        assert!(!retries.tried(&account) && !retries.due(&account, after(700)));
        assert!(retries.due(&account, after(730)));
    }

    #[test]
    fn each_account_has_its_own_tries() {
        let mut retries = SyncRetries::default();
        let start = Instant::now();
        let (one, other) = (AccountId::default(), AccountId::new("work"));
        retries.trying(&one, start);
        assert!(!retries.due(&other, start) && !retries.tried(&other));
        // coming back to it starts nothing
        assert!(!retries.due(&one, start) && retries.tried(&one));
    }
}
