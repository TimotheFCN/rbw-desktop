//! The accounts on this computer: the list every window shows, asked of
//! the backend every couple of seconds while a window is open, so that
//! locking and signing in or out done anywhere, by the command line or the
//! lock timeout too, shows everywhere at once; and the account menu the
//! screens share.

use std::time::{Duration, Instant};

use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Global, ParentElement as _,
    Task, Window,
};
use rbw_desktop_core::{Account, AccountId, Backend, LockState, Result, Server, SshService};
use rbw_desktop_ui::{
    Confirmation, IconName, Opening, Popover, avatar, menu_item, menu_separator, popover,
};

use crate::alerts;
use crate::backend::{self, Load};
use crate::clipboard;
use crate::sync_trouble::SyncRetries;

/// How long after an answer the accounts are asked again whether they
/// locked, unlocked or synced, while a window shows them.
const POLL: Duration = Duration::from_secs(2);
/// How long while no window shows, such as while the app waits in the menu
/// bar or its windows are minimised: often enough to clear the clipboard
/// soon after a lock, and to keep the menu bar item's Lock up to date. A
/// window that opens asks at once.
const POLL_HIDDEN: Duration = Duration::from_secs(30);
/// How long without typing in a vault before the next character asks for the
/// accounts: the vault may have locked since the last answer, and what is
/// typed may be its master password.
const TYPING_PAUSE: Duration = Duration::from_secs(1);

/// The accounts on this computer and their state, shared by every window.
pub struct Accounts {
    list: Load<Vec<Account>>,
    /// The account chosen last in the main window, which the menu bar panel
    /// follows too.
    chosen: Option<AccountId>,
    refresh_task: Task<()>,
    timing: Timing,
    /// Whether something asked again while a call was on the way, which
    /// may have read the accounts before what changed them: its answer
    /// gives way to one more call.
    pending_refresh: bool,
    /// When the app last tried to sync the accounts that stopped syncing.
    pub sync_retries: SyncRetries,
    _poll: Task<()>,
}

/// When the accounts are due to be asked for again.
struct Timing {
    /// Whether the accounts are being asked for. One call at a time: rbw
    /// may take longer than the poll, and a call is never dropped for
    /// another, which would leave its process running.
    in_flight: bool,
    /// When the last answer came.
    completed_at: Instant,
    /// When someone last typed in a vault.
    typed_at: Option<Instant>,
}

impl Timing {
    fn new(now: Instant) -> Self {
        Self {
            in_flight: false,
            completed_at: now,
            typed_at: None,
        }
    }

    fn answered(&mut self, now: Instant) {
        self.in_flight = false;
        self.completed_at = now;
    }

    /// How long the poll waits before it looks again, or `None` when it is
    /// time to ask. It looks again when that will be, but at least every
    /// [`POLL`], as the accounts may come to be `watched` meanwhile.
    fn wait(&self, watched: bool, now: Instant) -> Option<Duration> {
        if self.in_flight {
            return Some(POLL);
        }
        let every = if watched { POLL } else { POLL_HIDDEN };
        let left = every.saturating_sub(now.duration_since(self.completed_at));
        (!left.is_zero()).then(|| left.min(POLL))
    }

    /// Notes that a character was typed, and says whether it is the first
    /// after a pause.
    fn typing_starts(&mut self, now: Instant) -> bool {
        self.typed_at
            .replace(now)
            .is_none_or(|before| now.duration_since(before) >= TYPING_PAUSE)
    }
}

/// Each time the accounts have been asked again, changed or not.
pub struct Refreshed;

impl EventEmitter<Refreshed> for Accounts {}

struct Shared(Entity<Accounts>);

impl Global for Shared {}

/// Starts asking for the accounts. Call once the backend is set up.
pub fn init(cx: &mut App) {
    let accounts = cx.new(|cx| {
        let poll = cx.spawn(async move |this, cx| {
            while let Ok(wait) = this.update(cx, |this: &mut Accounts, cx| this.poll(cx)) {
                cx.background_executor().timer(wait).await;
            }
        });
        let mut this = Accounts {
            list: Load::Loading,
            chosen: None,
            refresh_task: Task::ready(()),
            pending_refresh: false,
            timing: Timing::new(Instant::now()),
            sync_retries: SyncRetries::default(),
            _poll: poll,
        };
        this.refresh(cx);
        this
    });
    cx.set_global(Shared(accounts));
}

impl Accounts {
    pub fn global(cx: &App) -> Entity<Self> {
        cx.global::<Shared>().0.clone()
    }

    pub fn load(&self) -> &Load<Vec<Account>> {
        &self.list
    }

    /// Every account, or none until they are known.
    pub fn list(&self) -> &[Account] {
        self.list.ready().map(Vec::as_slice).unwrap_or_default()
    }

    pub fn get(&self, id: &AccountId) -> Option<&Account> {
        self.list().iter().find(|account| account.id == *id)
    }

    /// The account the windows show: the one chosen last if it still
    /// exists, else the first unlocked one, else the first signed in to,
    /// else the first.
    pub fn current(&self) -> Option<&Account> {
        current(self.list(), self.chosen.as_ref())
    }

    /// The account the windows show from now on, which may not be listed
    /// yet, such as one just added.
    pub fn choose(&mut self, id: Option<AccountId>, cx: &mut Context<Self>) {
        if self.chosen != id {
            self.chosen = id;
            cx.notify();
        }
    }

    /// Asks for the accounts again now, such as after unlocking one. While
    /// a call is on the way, one more follows it, whose answer is the one
    /// shown.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.timing.in_flight {
            self.pending_refresh = true;
            return;
        }
        self.timing.in_flight = true;
        self.refresh_task = backend::request(
            cx,
            |backend| backend.accounts(),
            |this, result, cx| {
                this.timing.answered(Instant::now());
                if std::mem::take(&mut this.pending_refresh) {
                    this.refresh(cx);
                    return;
                }
                match result {
                    Ok(accounts) => this.settle(accounts, cx),
                    // A poll failing once leaves the accounts as they were;
                    // only a list that was never read says why.
                    Err(error) => {
                        if this.list.ready().is_none() {
                            this.list = Load::Failed(error);
                            cx.notify();
                        }
                    }
                }
                cx.emit(Refreshed);
            },
        );
    }

    /// Asks for the accounts if it is time to, and says how long to wait
    /// before looking again.
    fn poll(&mut self, cx: &mut Context<Self>) -> Duration {
        // A secret on the clipboard goes soon after its account locks, even
        // while no window shows.
        let watched = any_window_shows(cx) || clipboard::has_pending_secret(cx);
        self.timing
            .wait(watched, Instant::now())
            .unwrap_or_else(|| {
                self.refresh(cx);
                POLL
            })
    }

    /// Someone types in a vault: after a pause, asks at once whether it is
    /// still unlocked rather than at the next poll.
    pub fn typed(&mut self, cx: &mut Context<Self>) {
        if self.timing.typing_starts(Instant::now()) {
            self.refresh_if_idle(cx);
        }
    }

    /// Asks for the accounts unless an answer is already on the way, for
    /// a window that wants them fresh without anything having changed.
    pub fn refresh_if_idle(&mut self, cx: &mut Context<Self>) {
        if !self.timing.in_flight {
            self.refresh(cx);
        }
    }

    fn settle(&mut self, mut accounts: Vec<Account>, cx: &mut Context<Self>) {
        // One being signed out of stays as it was until that is done: rbw
        // locks it first, and its lock screen would flash by.
        for account in &mut accounts {
            if signing_out(&account.id, cx)
                && let Some(before) = self.get(&account.id)
            {
                *account = before.clone();
            }
        }
        if self.list.ready() == Some(&accounts) {
            return;
        }
        // A secret copied from an account that locked or signed out goes
        // with it, and once none is unlocked, any secret.
        let closed = closed(self.list(), &accounts);
        for account in &closed {
            clipboard::account_closed(account, cx);
        }
        let none_unlocked = !accounts
            .iter()
            .any(|account| account.state == LockState::Unlocked);
        if !closed.is_empty() && none_unlocked {
            clipboard::all_closed(cx);
        }
        crate::vault_cache::follow_accounts(self.list(), &accounts, cx);
        self.list = Load::Ready(accounts);
        cx.notify();
    }
}

/// Whether the account is unlocked, as far as the app knows.
pub fn unlocked(id: &AccountId, cx: &App) -> bool {
    let accounts = Accounts::global(cx).read(cx);
    accounts
        .get(id)
        .is_some_and(|account| account.state == LockState::Unlocked)
}

/// The accounts unlocked `before` that aren't any more `now`: locked,
/// signed out or removed.
fn closed(before: &[Account], now: &[Account]) -> Vec<AccountId> {
    before
        .iter()
        .filter(|before| {
            before.state == LockState::Unlocked
                && !now
                    .iter()
                    .any(|now| now.id == before.id && now.state == LockState::Unlocked)
        })
        .map(|account| account.id.clone())
        .collect()
}

/// Whether any of the app's windows is on screen.
fn any_window_shows(cx: &mut App) -> bool {
    cx.windows().into_iter().any(|handle| {
        handle
            .update(cx, |_, window, _| window.is_visible())
            .unwrap_or(false)
    })
}

/// The account the windows show: `chosen` if it is listed, else the first
/// unlocked one, else the first signed in to, else the first.
fn current<'a>(accounts: &'a [Account], chosen: Option<&AccountId>) -> Option<&'a Account> {
    chosen
        .and_then(|id| accounts.iter().find(|account| account.id == *id))
        .or_else(|| {
            accounts
                .iter()
                .find(|account| account.state == LockState::Unlocked)
        })
        .or_else(|| {
            accounts
                .iter()
                .find(|account| account.state != LockState::SignedOut)
        })
        .or_else(|| accounts.first())
}

/// [`Accounts::refresh`] from anywhere.
pub fn refresh(cx: &mut App) {
    Accounts::global(cx).update(cx, |accounts, cx| accounts.refresh(cx));
}

/// [`Accounts::refresh_if_idle`] from anywhere.
pub fn refresh_if_idle(cx: &mut App) {
    Accounts::global(cx).update(cx, |accounts, cx| accounts.refresh_if_idle(cx));
}

/// The accounts being signed out of or removed, so that asking twice does
/// it once.
#[derive(Default)]
struct SigningOut(std::collections::HashSet<AccountId>);

impl Global for SigningOut {}

/// Marks the account as being signed out of or removed, unless it is
/// already.
fn begin(id: &AccountId, cx: &mut App) -> bool {
    let begun = cx.default_global::<SigningOut>().0.insert(id.clone());
    if begun {
        // what shows the account says so
        Accounts::global(cx).update(cx, |_, cx| cx.notify());
    }
    begun
}

fn end(id: &AccountId, cx: &mut App) {
    cx.default_global::<SigningOut>().0.remove(id);
    Accounts::global(cx).update(cx, |_, cx| cx.notify());
}

/// Asks, then signs out of the account, which stays in the list with its
/// settings.
pub fn sign_out(account: &Account, window: &mut Window, cx: &mut App) {
    if signing_out(&account.id, cx) {
        return;
    }
    let confirmation = Confirmation {
        title: format!("Sign out of {}?", name(account)).into(),
        message: "Its vault is removed from this computer, for the rbw command line too. \
                  The account and its settings stay, for when you sign in again."
            .into(),
        confirm: "Sign Out".into(),
        destructive: true,
    };
    let id = account.id.clone();
    alerts::confirm(confirmation, window, cx, move |window, cx| {
        run(id, window, cx, |backend, id| {
            backend.sign_out(id).map(|()| None)
        });
    });
}

/// Asks, then removes the account, which is signed out, from this computer,
/// with its settings and the SSH agent set up for it. The question says
/// whether there is one, so it comes once the backend knows, and goes if
/// the account is signed in to meanwhile.
pub fn remove(account: &Account, window: &mut Window, cx: &mut App) {
    let id = account.id.clone();
    if !begin(&id, cx) {
        return;
    }
    let name = distinct_name(account, Accounts::global(cx).read(cx).list());
    let asked = id.clone();
    let service = backend::call(cx, move |backend| backend.ssh_service(&asked));
    let window = window.window_handle();
    cx.spawn(async move |cx| {
        let service = service.await.ok();
        cx.update(|cx| {
            end(&id, cx);
            window
                .update(cx, |_, window, cx| {
                    let shown = id.clone();
                    let signed_out = move |cx: &App| {
                        Accounts::global(cx)
                            .read(cx)
                            .get(&shown)
                            .is_some_and(|account| account.state == LockState::SignedOut)
                    };
                    let confirmation = removal(&name, service.as_ref());
                    alerts::confirm_while(confirmation, signed_out, window, cx, |window, cx| {
                        run(id, window, cx, remove_signed_out);
                    });
                })
                .ok();
        });
    })
    .detach();
}

/// Removes the account if it is still signed out, which the list the app
/// shows may be seconds late to know.
fn remove_signed_out(backend: &dyn Backend, id: &AccountId) -> Result<NotDone> {
    if backend.account(id)?.state != LockState::SignedOut {
        return Ok(Some(
            "This account is signed in again, so it wasn't removed.",
        ));
    }
    backend.remove_account(id).map(|()| None)
}

/// The question before removing an account whose SSH agent is as `service`
/// says, if that is known.
fn removal(name: &str, service: Option<&SshService>) -> Confirmation {
    let message = match service {
        Some(SshService::Installed) => {
            "The account and its settings are deleted from this computer, for the rbw command \
             line too. So is its SSH agent: ssh and git can no longer use its keys. The vault \
             on the server stays."
        }
        Some(_) => {
            "The account and its settings are deleted from this computer, for the rbw command \
             line too. The vault on the server stays."
        }
        None => {
            "The account and its settings are deleted from this computer, for the rbw command \
             line too. So is its SSH agent, if it is set up. The vault on the server stays."
        }
    };
    Confirmation {
        title: format!("Remove {name}?").into(),
        message: message.into(),
        confirm: "Remove".into(),
        destructive: true,
    }
}

/// Why what was asked wasn't done, though nothing failed.
type NotDone = Option<&'static str>;

/// Runs `call` for the account, once however often it is asked. The window
/// that asked says so if it fails, or why it did nothing.
fn run(
    id: AccountId,
    window: &mut Window,
    cx: &mut App,
    call: fn(&dyn Backend, &AccountId) -> Result<NotDone>,
) {
    if !begin(&id, cx) {
        return;
    }
    let asked = id.clone();
    let done = backend::call(cx, move |backend| call(backend, &asked));
    let window = window.window_handle();
    cx.spawn(async move |cx| {
        let result = done.await;
        cx.update(|cx| {
            end(&id, cx);
            let problem = match &result {
                Ok(not_done) => not_done.map(Into::into),
                Err(error) => Some(backend::explain(error)),
            };
            if let Some(problem) = problem {
                window
                    .update(cx, |_, window, cx| alerts::toast(problem, window, cx))
                    .ok();
            }
            refresh(cx);
        });
    })
    .detach();
}

/// Whether the account is being signed out of or removed.
pub fn signing_out(id: &AccountId, cx: &App) -> bool {
    cx.try_global::<SigningOut>()
        .is_some_and(|signing_out| signing_out.0.contains(id))
}

/// What a screen asks of the window that shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    /// Show this account, in whatever state it is.
    Show(AccountId),
    AddAccount,
    /// Ask, then sign out of this account, which stays in the list.
    SignOut(AccountId),
    /// Ask, then remove this signed-out account from this computer.
    Remove(AccountId),
    /// Leave adding an account for the account shown before.
    CancelAdd,
    /// Signing in to this account succeeded: show it once its new state is
    /// known.
    SignedIn(AccountId),
    /// The person locked this account in the window.
    Locked(AccountId),
}

pub fn name(account: &Account) -> String {
    account
        .email
        .clone()
        .unwrap_or_else(|| account.id.to_string())
}

/// The account's name where it must not be taken for another: with its
/// server when another account has the same address.
fn distinct_name(account: &Account, accounts: &[Account]) -> String {
    let shared = accounts
        .iter()
        .any(|other| other.id != account.id && name(other).eq_ignore_ascii_case(&name(account)));
    if shared {
        format!("{} on {}", name(account), server_name(&account.server))
    } else {
        name(account)
    }
}

/// How people know the server: its host name.
pub fn server_name(server: &Server) -> String {
    match server {
        Server::BitwardenCom => "bitwarden.com".to_string(),
        Server::BitwardenEu => "bitwarden.eu".to_string(),
        Server::SelfHosted(url) => {
            let rest = url.split_once("://").map_or(url.as_str(), |(_, rest)| rest);
            rest.split('/').next().unwrap_or(rest).to_string()
        }
    }
}

/// The account's name where there is little room, as in the sidebar: the
/// part of its email before the @ when it is the only account, which can't
/// be mistaken for another.
pub fn short_name(account: &Account, accounts: &[Account]) -> String {
    let name = name(account);
    match name.split_once('@') {
        Some((local, _)) if accounts.len() <= 1 && !local.is_empty() => local.to_string(),
        _ => name,
    }
}

fn state(account: &Account) -> &'static str {
    match account.state {
        LockState::Unlocked => "Unlocked",
        LockState::Locked => "Locked",
        LockState::SignedOut => "Signed out",
    }
}

/// A screen that offers the account menu.
pub trait AccountMenu: EventEmitter<Request> + Sized + 'static {
    fn menu_open(&self) -> bool;
    fn set_menu_open(&mut self, open: bool);
    fn menu_focus(&self) -> &FocusHandle;
    /// Where the keyboard goes back to when the menu closes.
    fn menu_return(&self, cx: &App) -> FocusHandle;
}

pub fn toggle<V: AccountMenu>(view: &mut V, window: &mut Window, cx: &mut Context<V>) {
    if view.menu_open() {
        close(view, window, cx);
    } else {
        view.set_menu_open(true);
        window.focus(view.menu_focus(), cx);
        cx.notify();
    }
}

fn close<V: AccountMenu>(view: &mut V, window: &mut Window, cx: &mut Context<V>) {
    view.set_menu_open(false);
    window.focus(&view.menu_return(cx), cx);
    cx.notify();
}

/// The account menu of a screen showing `current`.
pub fn menu<V: AccountMenu>(
    view: &V,
    _accounts: &[Account],
    current: &AccountId,
    opening: Opening,
    cx: &mut Context<V>,
) -> Popover {
    let this = cx.entity().downgrade();
    let owner = cx.entity();
    let current = current.clone();
    popover(
        "account-menu",
        view.menu_open(),
        view.menu_focus(),
        "Accounts",
    )
    .opening(opening)
    .on_dismiss(move |window, cx| {
        this.update(cx, |this, cx| close(this, window, cx)).ok();
    })
    .when_shown(move |mut menu, _, cx| {
        let accounts: Vec<Account> = Accounts::global(cx).read(cx).list().to_vec();
        let signed_out = accounts
            .iter()
            .any(|account| account.id == current && account.state == LockState::SignedOut);
        owner.update(cx, |_, cx| {
            for account in &accounts {
                let name = name(account);
                menu = menu.child(
                    menu_item(
                        gpui::ElementId::Name(format!("account-{}", account.id.profile()).into()),
                        name.clone(),
                    )
                    .leading(avatar(&name, cx))
                    .detail(state(account))
                    .checked(account.id == current)
                    .on_click(choose(Request::Show(account.id.clone()), cx)),
                );
            }
            menu.child(menu_separator(cx))
                .child(
                    menu_item("add-account", "Add Account…")
                        .icon(IconName::Plus)
                        .on_click(choose(Request::AddAccount, cx)),
                )
                .child(if signed_out {
                    menu_item("remove-account", "Remove Account…")
                        .on_click(choose(Request::Remove(current.clone()), cx))
                } else {
                    menu_item("sign-out", "Sign Out…")
                        .on_click(choose(Request::SignOut(current.clone()), cx))
                })
        })
    })
}

/// A menu item's click: closes the menu and makes the request.
fn choose<V: AccountMenu>(
    request: Request,
    cx: &mut Context<V>,
) -> impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static {
    cx.listener(move |this: &mut V, _, window, cx| {
        close(this, window, cx);
        cx.emit(request.clone());
    })
}

#[cfg(test)]
mod tests {
    use rbw_desktop_core::{Error, FakeBackend, Operation};

    use super::*;

    fn account(profile: &str, state: LockState) -> Account {
        Account {
            id: AccountId::new(profile),
            email: Some(format!("{profile}@example.com")),
            server: Server::BitwardenCom,
            state,
            touch_id_ready: false,
            last_sync: None,
            sync_error: None,
        }
    }

    /// When the poll asks, in milliseconds, until `end`, on a clock that
    /// only this moves: each answer takes `call`, and the accounts are
    /// watched when `watched` says so.
    fn asks(call: u64, end: u64, watched: impl Fn(u64) -> bool) -> Vec<u64> {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut timing = Timing::new(start);
        let (mut asked, mut answer, mut look) = (vec![], None, 0);
        for now in 0..=end {
            if answer == Some(now) {
                timing.answered(at(now));
                answer = None;
            }
            if look == now {
                let wait = timing.wait(watched(now), at(now)).unwrap_or_else(|| {
                    assert!(answer.is_none(), "two calls at once");
                    asked.push(now);
                    timing.in_flight = true;
                    answer = Some(now + call);
                    POLL
                });
                assert!(!wait.is_zero() && wait <= POLL);
                look = now + wait.as_millis() as u64;
            }
        }
        asked
    }

    #[test]
    fn a_window_asks_two_seconds_after_each_answer() {
        assert_eq!(asks(30, 8200, |_| true), [2000, 4030, 6060, 8090]);
        // a slow rbw gets as long to rest, and never two calls
        assert_eq!(asks(1900, 10000, |_| true), [2000, 5900, 9800]);
        let slow = asks(7000, 40000, |_| true);
        assert!(slow.windows(2).all(|two| {
            let rest = two[1] - (two[0] + 7000);
            (2000..4000).contains(&rest)
        }));
    }

    #[test]
    fn without_a_window_it_asks_every_half_minute() {
        assert_eq!(asks(30, 65000, |_| false), [30000, 60030]);
        // one that shows again, though nothing says so, is noticed soon
        let asked = asks(30, 12000, |now| now > 7500);
        assert_eq!(asked, [8000, 10030]);
    }

    #[test]
    fn typing_asks_once_after_a_pause() {
        let start = Instant::now();
        let mut timing = Timing::new(start);
        let mut starts = |ms: u64| timing.typing_starts(start + Duration::from_millis(ms));
        assert!(starts(0));
        // steady typing asks no more, however long it goes on
        assert!((1..100).all(|key| !starts(key * 300)));
        assert!(starts(99 * 300 + 1000));
        assert!(!starts(99 * 300 + 1100));
    }

    #[test]
    fn removing_says_what_goes() {
        let name = "alex@example.com";
        let with_agent = removal(name, Some(&SshService::Installed));
        let without = removal(name, Some(&SshService::NotInstalled));
        let others = SshService::InstalledForOther(AccountId::new("work"));
        let unknown = removal(name, None);
        assert_eq!(with_agent.title, without.title);
        for confirmation in [&with_agent, &without, &unknown] {
            assert!(confirmation.message.contains("its settings"));
        }
        assert!(with_agent.message.contains("SSH agent: ssh"));
        assert!(unknown.message.contains("SSH agent, if it is set up"));
        assert!(!without.message.contains("SSH"));
        assert_eq!(removal(name, Some(&others)).message, without.message);
    }

    #[test]
    fn only_a_signed_out_account_is_removed() {
        let fake = FakeBackend::new();
        let id = fake.accounts().unwrap().remove(0).id;
        fake.unlock(&id, &FakeBackend::PASSWORD.into()).unwrap();
        // signed in to since the question was asked, unlocked or locked
        assert!(remove_signed_out(&fake, &id).unwrap().is_some());
        fake.lock(&id).unwrap();
        assert!(remove_signed_out(&fake, &id).unwrap().is_some());
        assert!(fake.account(&id).is_ok());

        fake.sign_out(&id).unwrap();
        // nor while nobody can say
        fake.fail(Operation::Account, Error::Timeout);
        assert_eq!(remove_signed_out(&fake, &id), Err(Error::Timeout));
        fake.succeed(Operation::Account);
        assert!(fake.account(&id).is_ok());
        assert_eq!(remove_signed_out(&fake, &id), Ok(None));
        assert_eq!(fake.account(&id), Err(Error::AccountNotFound));
    }

    #[test]
    fn accounts_that_share_an_address_go_by_their_server_too() {
        let home = account("alex", LockState::SignedOut);
        let mut work = account("alex-2", LockState::Locked);
        assert_eq!(
            distinct_name(&home, &[home.clone(), work.clone()]),
            "alex@example.com"
        );
        work.email = Some("Alex@example.com".into());
        work.server = Server::SelfHosted("https://vault.example.com".into());
        let both = [home.clone(), work.clone()];
        assert_eq!(
            distinct_name(&home, &both),
            "alex@example.com on bitwarden.com"
        );
        assert_eq!(
            distinct_name(&work, &both),
            "Alex@example.com on vault.example.com"
        );
    }

    #[test]
    fn servers_by_their_host() {
        assert_eq!(server_name(&Server::BitwardenEu), "bitwarden.eu");
        assert_eq!(
            server_name(&Server::SelfHosted("https://vault.example.com/".into())),
            "vault.example.com"
        );
        assert_eq!(
            server_name(&Server::SelfHosted("http://127.0.0.1:8080".into())),
            "127.0.0.1:8080"
        );
    }

    #[test]
    fn the_current_account_is_the_chosen_then_an_unlocked_one() {
        let accounts = [
            account("home", LockState::Locked),
            account("work", LockState::Unlocked),
        ];
        let id = |account: Option<&Account>| account.map(|account| account.id.clone());
        assert_eq!(id(current(&accounts, None)), Some(accounts[1].id.clone()));
        assert_eq!(
            id(current(&accounts, Some(&accounts[0].id))),
            Some(accounts[0].id.clone())
        );
        let gone = AccountId::new("gone");
        assert_eq!(
            id(current(&accounts, Some(&gone))),
            Some(accounts[1].id.clone())
        );
        // signed out, one only shows when chosen or alone
        let accounts = [
            account("old", LockState::SignedOut),
            account("home", LockState::Locked),
        ];
        assert_eq!(id(current(&accounts, None)), Some(accounts[1].id.clone()));
        assert_eq!(
            id(current(&accounts, Some(&accounts[0].id))),
            Some(accounts[0].id.clone())
        );
        assert_eq!(
            id(current(&accounts[..1], None)),
            Some(accounts[0].id.clone())
        );
        assert_eq!(
            id(current(&accounts[..1], None)),
            Some(accounts[0].id.clone())
        );
        assert!(current(&[], None).is_none());
    }

    #[test]
    fn the_only_account_goes_by_its_name() {
        let home = account("alex.martin", LockState::Unlocked);
        let work = account("alex", LockState::Locked);
        assert_eq!(
            short_name(&home, std::slice::from_ref(&home)),
            "alex.martin"
        );
        assert_eq!(
            short_name(&home, &[home.clone(), work]),
            "alex.martin@example.com"
        );
    }
}
