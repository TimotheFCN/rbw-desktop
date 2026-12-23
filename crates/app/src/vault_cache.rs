//! The lists of each unlocked account's vault, kept between the views that
//! show them, such as the main window's vault and the menu bar panel, so
//! that one opening shows what another read at once while it reads them
//! again. What an account kept goes when it locks or signs out, and is
//! marked stale when it syncs ([`crate::accounts`] tells this module).
//!
//! The items used since an account unlocked are kept too, on top of the
//! record of them the backend reads: that may be read before the last use
//! is written, but nothing else than this app writes it.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::SystemTime;

use gpui::{App, AppContext as _, Context, Entity, Global};
use rbw_desktop_core::{Account, AccountId, Folder, ItemId, ItemSummary, LockState};

/// What was read of one account's vault.
#[derive(Clone, Debug, Default)]
pub struct VaultSnapshot {
    /// The account's last sync when the lists were read.
    pub last_sync: Option<SystemTime>,
    pub items: Vec<Arc<ItemSummary>>,
    /// How many more the vault has that can't be shown, once known.
    pub left_out: Option<usize>,
    pub folders: Vec<Folder>,
    /// The items used last, most recent first.
    pub recent: Vec<ItemId>,
    /// Whether the vault synced since, so that the lists are to be read
    /// again; until then they still stand in.
    pub stale: bool,
}

/// How many items used are kept for an account, as many as the backend's
/// record.
const USED: usize = 20;

#[derive(Default)]
pub struct VaultCache {
    accounts: HashMap<AccountId, VaultSnapshot>,
    /// The items used since each account unlocked, most recent first.
    used: HashMap<AccountId, Vec<ItemId>>,
}

struct Shared(Entity<VaultCache>);

impl Global for Shared {}

/// Keeps nothing yet. Call once the backend is set up, before
/// [`crate::accounts::init`].
pub fn init(cx: &mut App) {
    let cache = cx.new(|_| VaultCache::default());
    cx.set_global(Shared(cache));
}

impl VaultCache {
    /// `None` until [`init`].
    pub fn global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<Shared>().map(|shared| shared.0.clone())
    }

    /// A copy of what was kept of the account's vault, stale or not, whose
    /// items are shared.
    pub fn get(&self, account: &AccountId) -> Option<VaultSnapshot> {
        let mut snapshot = self.accounts.get(account)?.clone();
        snapshot.recent = self.recent(account, snapshot.recent);
        Some(snapshot)
    }

    /// Notes that an item was used.
    fn used(&mut self, account: &AccountId, item: &ItemId) {
        let used = self.used.entry(account.clone()).or_default();
        used.retain(|known| known != item);
        used.insert(0, item.clone());
        used.truncate(USED);
    }

    /// The account's items used last, from the backend's record as it was
    /// `read` and what was used here since.
    fn recent(&self, account: &AccountId, read: Vec<ItemId>) -> Vec<ItemId> {
        let Some(used) = self.used.get(account) else {
            return read;
        };
        let before = read.into_iter().filter(|item| !used.contains(item));
        used.iter().cloned().chain(before).take(USED).collect()
    }

    /// Keeps what was just read of the account's vault.
    pub fn put(&mut self, account: AccountId, snapshot: VaultSnapshot, cx: &mut Context<Self>) {
        self.accounts.insert(account, snapshot);
        cx.notify();
    }

    /// Keeps how many items can't be shown, which can be known later than
    /// the others.
    fn left_out(&mut self, account: &AccountId, count: usize) {
        if let Some(snapshot) = self.accounts.get_mut(account) {
            snapshot.left_out = Some(count);
        }
    }

    /// Marks what was kept of the account as to be read again.
    pub fn invalidate(&mut self, account: &AccountId, cx: &mut Context<Self>) {
        if let Some(snapshot) = self.accounts.get_mut(account)
            && !snapshot.stale
        {
            snapshot.stale = true;
            cx.notify();
        }
    }

    /// Forgets what was kept of the account, as when it locks.
    pub fn clear_account(&mut self, account: &AccountId, cx: &mut Context<Self>) {
        self.used.remove(account);
        if self.accounts.remove(account).is_some() {
            cx.notify();
        }
    }

    /// Follows a change of the accounts: an account no longer unlocked
    /// loses what was kept, one that synced since is marked stale.
    /// Whether that changed anything.
    fn follow(&mut self, accounts: &[Account]) -> bool {
        let unlocked = |id: &AccountId| {
            accounts
                .iter()
                .any(|account| account.id == *id && account.state == LockState::Unlocked)
        };
        let before = self.accounts.len();
        self.accounts.retain(|id, _| unlocked(id));
        self.used.retain(|id, _| unlocked(id));
        let mut changed = self.accounts.len() != before;
        for account in accounts {
            if let Some(snapshot) = self.accounts.get_mut(&account.id)
                && !snapshot.stale
                && snapshot.last_sync != account.last_sync
            {
                snapshot.stale = true;
                changed = true;
            }
        }
        changed
    }
}

/// [`VaultCache::get`] from anywhere.
pub fn get(account: &AccountId, cx: &App) -> Option<VaultSnapshot> {
    VaultCache::global(cx)?.read(cx).get(account)
}

/// [`VaultCache::used`] from anywhere.
pub fn used(account: &AccountId, item: &ItemId, cx: &mut App) {
    if let Some(cache) = VaultCache::global(cx) {
        cache.update(cx, |cache, _| cache.used(account, item));
    }
}

/// [`VaultCache::recent`] from anywhere.
pub fn recent(account: &AccountId, read: Vec<ItemId>, cx: &App) -> Vec<ItemId> {
    match VaultCache::global(cx) {
        Some(cache) => cache.read(cx).recent(account, read),
        None => read,
    }
}

/// [`VaultCache::put`] from anywhere, unless the account locked while its
/// vault was read.
pub fn put(account: AccountId, snapshot: VaultSnapshot, cx: &mut App) {
    if !crate::accounts::unlocked(&account, cx) {
        return;
    }
    if let Some(cache) = VaultCache::global(cx) {
        cache.update(cx, |cache, cx| cache.put(account, snapshot, cx));
    }
}

/// [`VaultCache::left_out`] from anywhere.
pub fn left_out(account: &AccountId, count: usize, cx: &mut App) {
    if let Some(cache) = VaultCache::global(cx) {
        cache.update(cx, |cache, _| cache.left_out(account, count));
    }
}

/// [`VaultCache::invalidate`] from anywhere.
pub fn invalidate(account: &AccountId, cx: &mut App) {
    if let Some(cache) = VaultCache::global(cx) {
        cache.update(cx, |cache, cx| cache.invalidate(account, cx));
    }
}

/// [`VaultCache::clear_account`] from anywhere.
pub fn clear_account(account: &AccountId, cx: &mut App) {
    if let Some(cache) = VaultCache::global(cx) {
        cache.update(cx, |cache, cx| cache.clear_account(account, cx));
    }
}

/// The accounts changed from `before` to `now`, as [`crate::accounts`]
/// read them.
pub fn follow_accounts(before: &[Account], now: &[Account], cx: &mut App) {
    if before == now {
        return;
    }
    if let Some(cache) = VaultCache::global(cx) {
        cache.update(cx, |cache, cx| {
            if cache.follow(now) {
                cx.notify();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(profile: &str, state: LockState) -> Account {
        Account {
            id: AccountId::new(profile),
            email: None,
            server: rbw_desktop_core::Server::BitwardenCom,
            state,
            last_sync: None,
            sync_error: None,
            touch_id_ready: false,
        }
    }

    fn ids(names: &[&str]) -> Vec<ItemId> {
        names.iter().map(|name| ItemId((*name).into())).collect()
    }

    /// A cache that read `recent` for the account.
    fn read(account: &AccountId, recent: &[&str]) -> VaultCache {
        let mut cache = VaultCache::default();
        let snapshot = VaultSnapshot {
            recent: ids(recent),
            ..Default::default()
        };
        cache.accounts.insert(account.clone(), snapshot);
        cache
    }

    #[test]
    fn an_item_used_comes_first_at_once() {
        let id = account("a", LockState::Unlocked).id;
        let mut cache = read(&id, &["bank", "router", "mail"]);
        let recent = |cache: &VaultCache| cache.get(&id).unwrap().recent;
        cache.used(&id, &ItemId("router".into()));
        assert_eq!(recent(&cache), ids(&["router", "bank", "mail"]));
        // one never used before, then the first again
        cache.used(&id, &ItemId("new".into()));
        cache.used(&id, &ItemId("router".into()));
        assert_eq!(recent(&cache), ids(&["router", "new", "bank", "mail"]));
        // what the backend read before those uses, or after, changes nothing
        for read in [
            ["bank", "router", "mail"].as_slice(),
            &["new", "router", "bank", "mail"],
            &["router", "new", "bank", "mail"],
        ] {
            let recent = cache.recent(&id, ids(read));
            assert_eq!(recent, ids(&["router", "new", "bank", "mail"]));
        }
    }

    #[test]
    fn as_many_recent_items_as_the_backend_keeps() {
        let id = account("a", LockState::Unlocked).id;
        let mut cache = read(&id, &["before"]);
        for item in 0..30 {
            cache.used(&id, &ItemId(item.to_string()));
        }
        let recent = cache.get(&id).unwrap().recent;
        assert_eq!(recent.len(), USED);
        assert_eq!(recent[0], ItemId("29".into()));
    }

    #[test]
    fn each_account_has_its_own_recent_items() {
        let (a, b) = (
            account("a", LockState::Unlocked).id,
            account("b", LockState::Unlocked).id,
        );
        let mut cache = read(&a, &["one"]);
        cache.used(&a, &ItemId("two".into()));
        assert_eq!(cache.recent(&b, ids(&["other"])), ids(&["other"]));
        assert!(cache.get(&b).is_none());
        cache.used(&b, &ItemId("other".into()));
        assert_eq!(cache.get(&a).unwrap().recent, ids(&["two", "one"]));
    }

    #[test]
    fn a_closed_account_forgets_the_items_used() {
        let id = account("a", LockState::Unlocked).id;
        let other = account("b", LockState::Unlocked);
        for now in [
            vec![other.clone(), account("a", LockState::Locked)],
            vec![other.clone(), account("a", LockState::SignedOut)],
            // removed
            vec![other.clone()],
        ] {
            let mut cache = read(&id, &["one"]);
            cache.used(&id, &ItemId("two".into()));
            cache.used(&other.id, &ItemId("theirs".into()));
            assert!(cache.follow(&now));
            assert!(cache.get(&id).is_none());
            // unlocked or signed in to again: only what the backend knows
            assert_eq!(cache.recent(&id, vec![]), vec![]);
            assert_eq!(cache.recent(&other.id, vec![]), ids(&["theirs"]));
        }
    }
}
