//! The app's record of each account's recently used items, which the menu
//! bar panel lists: an item counts as used when something of it is copied,
//! when it is opened with a click, its website opened, or it is saved.

use gpui::App;
use rbw_desktop_core::{AccountId, ItemId};

use crate::{accounts, backend, vault_cache};

/// Notes a use of the item: at once in what the app holds, then in the
/// backend's record. One that ends after its account locked, signed out or
/// was removed is not noted, as it would bring back what that forgot.
pub fn used(account: &AccountId, item: &ItemId, cx: &mut App) {
    if !accounts::unlocked(account, cx) {
        return;
    }
    vault_cache::used(account, item, cx);
    let (account, item) = (account.clone(), item.clone());
    backend::forget(cx, move |backend| backend.item_used(&account, &item));
}
