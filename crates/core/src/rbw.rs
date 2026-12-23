//! The backend that drives the `rbw` command line of rbw-ng: one short
//! process per call, `RBW_PROFILE` for the account, JSON in and out. The
//! vault stays unlocked in each profile's `rbw-agent` between calls.

mod command_line;
mod icons;
mod json;
mod process;
mod vault_file;

use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::time::Duration;

use command_line::Link;
use icons::IconCache;
use json::{ItemJson, ProfileJson, ProfileStatusJson, StatusJson, WithLeftOutJson, item_list};
pub use process::RBW_ENV;
use process::{Failure, Rbw, Wait};

use crate::{
    Account, AccountId, AccountSettings, Backend, CharacterClasses, Characters, CommandLineTool,
    Error, Folder, FolderId, GeneratorOptions, Item, ItemData, ItemId, ItemList, ItemSummary,
    LockState, LoginCode, OtherRbw, Preferences, Result, Secret, Server, SignInWatch, SortOrder,
    SshAgentStatus, SshService, SshUses, VerificationCode, WebsiteIcon, WindowPlace, icon,
};

/// The release whose `rbw item list` has `--with-left-out`.
const WITH_LEFT_OUT: [u64; 3] = [1, 23, 0];

/// How many recently used items each account keeps.
const RECENT: usize = 20;

/// The rbw-ng release with everything this backend uses.
pub const REQUIRED_RBW: &str = "1.19.0";

pub struct RbwBackend {
    rbw: Rbw,
    home: PathBuf,
    /// The command line tool, when the app runs its bundled `rbw`.
    command_line: Option<Link>,
    preferences: PathBuf,
    /// Each account's recently used items: ids only.
    recent: PathBuf,
    /// Held while the recent items are read and written back.
    recent_lock: Mutex<()>,
    /// Held while the preferences are read or written, so that
    /// `website_icons` stays what the file says.
    preferences_lock: Mutex<()>,
    /// [`Preferences::website_icons`] as last read or saved, so that each
    /// icon doesn't read the preferences: one of the `ICONS_` values.
    website_icons: AtomicU8,
    icons: IconCache,
    /// The accounts whose local vault says what the list leaves out. One
    /// that rbw-ng wrote before 1.23 doesn't, and asking rbw then syncs it.
    says_left_out: Mutex<HashSet<AccountId>>,
}

const ICONS_UNKNOWN: u8 = 0;
const ICONS_OFF: u8 = 1;
const ICONS_ON: u8 = 2;

impl RbwBackend {
    /// Finds an `rbw` that is [`REQUIRED_RBW`] or later: the one in
    /// [`RBW_ENV`], else the one bundled with this program, else, for a
    /// build without one, the one on `PATH`.
    pub fn new() -> Result<Self> {
        let rbw = Rbw::find()?;
        let dirs = app_dirs()?;
        let home = directories::BaseDirs::new()
            .ok_or_else(|| Error::Other("this system has no home folder".into()))?
            .home_dir()
            .to_path_buf();
        let folder = if cfg!(target_os = "macos") {
            PathBuf::from("/usr/local/bin")
        } else {
            home.join(".local/bin")
        };
        Ok(Self {
            command_line: rbw.own().map(|own| Link::new(&folder, own)),
            rbw,
            home,
            preferences: dirs.config_dir().join("preferences.json"),
            recent: dirs.config_dir().join("recent.json"),
            recent_lock: Mutex::new(()),
            preferences_lock: Mutex::new(()),
            website_icons: AtomicU8::new(ICONS_UNKNOWN),
            icons: IconCache::new(dirs.cache_dir().join("icons")),
            says_left_out: Mutex::default(),
        })
    }

    fn run(&self, account: &AccountId, args: &[&str], wait: Wait) -> Result<()> {
        self.rbw.run(Some(account), args, None, wait)?;
        Ok(())
    }

    fn run_with_secret(
        &self,
        account: &AccountId,
        args: &[&str],
        secret: &Secret,
        wait: Wait,
    ) -> Result<()> {
        self.rbw
            .run(Some(account), args, Some(secret.expose().as_bytes()), wait)?;
        Ok(())
    }

    fn json<T: serde::de::DeserializeOwned>(
        &self,
        account: &AccountId,
        args: &[&str],
        stdin: Option<&[u8]>,
        wait: Wait,
    ) -> Result<T> {
        self.rbw.json(Some(account), args, stdin, wait)
    }

    fn profiles(&self) -> Result<Vec<ProfileJson>> {
        self.rbw
            .json(None, &["profiles", "--json"], None, Wait::Local)
    }

    /// Every account from one `rbw status --json` each, for an rbw without
    /// `rbw profiles --status`. An account whose status fails is left out,
    /// unless every one fails.
    fn accounts_one_by_one(&self) -> Result<Vec<Account>> {
        let mut accounts = vec![];
        let mut failed = None;
        for profile in self.profiles()? {
            match self.account(&AccountId::new(profile.profile.unwrap_or_default())) {
                Ok(account) => accounts.push(account),
                Err(error) => failed = failed.or(Some(error)),
            }
        }
        match failed {
            Some(error) if accounts.is_empty() => Err(error),
            _ => Ok(accounts),
        }
    }

    fn item_json(&self, account: &AccountId, item: &ItemId) -> Result<ItemJson> {
        self.json(account, &["item", "get", "--", &item.0], None, Wait::Local)
    }

    fn save(&self, account: &AccountId, args: &[&str], item: &ItemJson) -> Result<ItemSummary> {
        Ok(self.save_or_fail(account, args, item)?)
    }

    /// [`Self::save`], with rbw's code for how it failed.
    fn save_or_fail(
        &self,
        account: &AccountId,
        args: &[&str],
        item: &ItemJson,
    ) -> Result<ItemSummary, Failure> {
        let input = json::to_stdin(item)?;
        let output = self
            .rbw
            .run(Some(account), args, Some(&input), Wait::Network)?;
        let saved: ItemJson = serde_json::from_slice(&output)
            .map_err(|error| Error::Other(format!("rbw answered with unexpected JSON: {error}")))?;
        Ok(saved
            .summary()
            .ok_or_else(|| Error::Other("rbw saved an item of an unknown kind".into()))?)
    }

    /// The account's SSH keys: `None` while it is locked or signed out.
    fn ssh_keys(&self, account: &AccountId) -> Result<Option<Vec<crate::SshKeySummary>>> {
        let list = |args: &[&str]| self.json::<Vec<ItemJson>>(account, args, None, Wait::Local);
        let kind = ["--type", "ssh-key"];
        // one damaged key fails the plain list. The other would sync first
        // with a local vault that can't tell what it leaves out, so it is
        // asked only once `items` or `left_out` found that this one can: with
        // a damaged key, `items` finds out as soon as the vault shows
        let says = self.says_left_out().contains(account);
        let without_damaged = says
            .then(|| self.with_left_out(account, &kind, Wait::Local))
            .filter(|listed| listed.as_ref().err().is_none_or(is_closed));
        let items = match without_damaged {
            Some(listed) => listed.map(|list| list.items),
            None => match list(&["item", "list", "--type", "ssh-key"]) {
                // an rbw without --type
                Err(Error::InvalidItem(_)) => list(&["item", "list"]),
                listed => listed,
            },
        };
        match items {
            Ok(items) => Ok(Some(items.iter().filter_map(ItemJson::ssh_key).collect())),
            Err(error) if is_closed(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn says_left_out(&self) -> std::sync::MutexGuard<'_, HashSet<AccountId>> {
        self.says_left_out
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The list with what it leaves out, from an rbw that can tell. It syncs
    /// first when the local vault is from before rbw-ng 1.23, and fails when
    /// that does. `only` narrows it.
    fn with_left_out(
        &self,
        account: &AccountId,
        only: &[&str],
        wait: Wait,
    ) -> Result<WithLeftOutJson> {
        let args = [&["item", "list", "--with-left-out"], only].concat();
        let list = self.json(account, &args, None, wait);
        let mut says = self.says_left_out();
        match &list {
            Ok(_) => says.insert(account.clone()),
            Err(_) => says.remove(account),
        };
        drop(says);
        list
    }

    fn items_with_left_out(&self, account: &AccountId, wait: Wait) -> Result<ItemList> {
        Ok(self.with_left_out(account, &[], wait)?.list())
    }

    /// The account's SSH agent service, without its keys.
    fn ssh_service_status(&self, account: &AccountId) -> Result<SshServiceStatus> {
        let status: SshStatusJson = self.json(
            account,
            &["ssh-agent", "status", "--json"],
            None,
            Wait::Local,
        )?;
        Ok(SshServiceStatus::from(status))
    }

    /// Whether websites' icons are on, from the preferences as last read
    /// or saved.
    fn website_icons_on(&self) -> Result<bool> {
        match self.website_icons.load(Ordering::Relaxed) {
            ICONS_ON => Ok(true),
            ICONS_OFF => Ok(false),
            _ => Ok(self.preferences()?.website_icons),
        }
    }

    fn remember_website_icons(&self, on: bool) {
        let value = if on { ICONS_ON } else { ICONS_OFF };
        self.website_icons.store(value, Ordering::Relaxed);
    }

    /// The preferences in their file. Call with `preferences_lock` held.
    fn read_preferences(&self) -> Result<Preferences> {
        let text = match std::fs::read_to_string(&self.preferences) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Preferences::default());
            }
            Err(error) => return Err(Error::Other(format!("can't read the preferences: {error}"))),
        };
        // preferences from a newer or broken file fall back to the defaults
        let defaults = Preferences::default();
        Ok(serde_json::from_str::<PreferencesJson>(&text)
            .map(|saved| Preferences {
                clipboard_clear: saved.clipboard_clear.map(Duration::from_secs),
                website_icons: saved.website_icons,
                generator: saved.generator.map_or(defaults.generator, Into::into),
                menu_bar: saved.menu_bar.unwrap_or(defaults.menu_bar),
                list_share: saved.list_share,
                sort: saved.sort.map_or(defaults.sort, Into::into),
                window: saved.window.map(Into::into),
                dismissed_rbw: saved.dismissed_rbw.map(|other| OtherRbw {
                    path: other.path,
                    version: other.version,
                }),
            })
            .unwrap_or(defaults))
    }

    fn lock_preferences(&self) -> std::sync::MutexGuard<'_, ()> {
        self.preferences_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn set_config(&self, account: &AccountId, key: &str, value: &str) -> Result<()> {
        self.run(account, &["config", "set", "--", key, value], Wait::Local)
    }

    /// Every account's recent items, by profile. Call with `recent_lock`
    /// held.
    fn read_recent(&self) -> Result<HashMap<String, Vec<String>>> {
        match std::fs::read_to_string(&self.recent) {
            // a broken file starts the record again
            Ok(text) => Ok(serde_json::from_str(&text).unwrap_or_default()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(HashMap::new()),
            Err(error) => Err(Error::Other(format!(
                "can't read the recent items: {error}"
            ))),
        }
    }

    /// Runs rbw's `purge` for the account, and forgets what the app itself
    /// remembers of its vault: before, as the app may quit while rbw purges,
    /// and after, for what came meanwhile. If rbw then fails to, only those
    /// memories are lost.
    fn purge(&self, account: &AccountId, args: &[&str]) -> Result<()> {
        self.forget_use(account);
        self.run(account, args, Wait::Local)?;
        self.forget_use(account);
        Ok(())
    }

    /// Forgets the account's icons and the items used last. They matter
    /// less than the login, so failing to doesn't fail the sign-out.
    fn forget_use(&self, account: &AccountId) {
        let _ = self.icons.forget(account);
        let _ = self.change_recent(|recent| {
            recent.remove(account.profile());
        });
    }

    fn change_recent(&self, change: impl FnOnce(&mut HashMap<String, Vec<String>>)) -> Result<()> {
        let _held = self
            .recent_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut recent = self.read_recent()?;
        change(&mut recent);
        write_json(&self.recent, &recent)
            .map_err(|error| Error::Other(format!("can't save the recent items: {error}")))
    }
}

/// Whether the vault is closed, so that no list of it can be had.
fn is_closed(error: &Error) -> bool {
    matches!(
        error,
        Error::Locked | Error::NotSignedIn | Error::PasswordRequired
    )
}

/// Writes `value` whole next to `path`, then moves it over the old file:
/// a file only this user can read, in a folder only this user can open.
/// Each write has a file of its own until it moves, so that two at once
/// never mix.
fn write_json(path: &Path, value: &impl serde::Serialize) -> std::io::Result<()> {
    static WRITES: AtomicU64 = AtomicU64::new(0);
    if let Some(dir) = path.parent() {
        private_dir(dir)?;
    }
    let text = serde_json::to_string_pretty(value).map_err(std::io::Error::other)?;
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(
        ".{}-{}.partial",
        std::process::id(),
        WRITES.fetch_add(1, Ordering::Relaxed)
    ));
    let partial = path.with_file_name(name);
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&partial)
        .and_then(|mut file| {
            file.write_all(text.as_bytes())?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&partial, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    written
}

/// Makes the folder, and the ones it is in, for this user only, and makes
/// it so if it was there already.
fn private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

// The app's folders, named after APP_ID's parts: macOS names them after the
// whole id, Linux after the last part in lower case, rbwdesktop. (rbw's
// profiles take the folders named rbw- and a name, so "rbw-desktop" would
// belong to a profile called desktop, whose rbw purge --all would remove
// them.)
const APP_ID_PARTS: [&str; 3] = ["io.github", "timothefcn", "RbwDesktop"];

fn app_dirs() -> Result<directories::ProjectDirs> {
    let [qualifier, organization, application] = APP_ID_PARTS;
    directories::ProjectDirs::from(qualifier, organization, application)
        .ok_or_else(|| Error::Other("this system has no home folder".into()))
}

/// A folder of the app's for what lasts as long as the login session, such
/// as a socket: `$XDG_RUNTIME_DIR/rbwdesktop` on Linux, its cache folder
/// elsewhere. It is made if missing, for this user only.
pub fn session_dir() -> Result<PathBuf> {
    let dirs = app_dirs()?;
    let dir = dirs.runtime_dir().unwrap_or(dirs.cache_dir()).to_path_buf();
    // one made before, as the icons' cache folder may be, is made private
    private_dir(&dir)
        .map_err(|error| Error::Other(format!("can't make {}: {error}", dir.display())))?;
    Ok(dir)
}

#[derive(serde::Deserialize)]
struct ConfigJson {
    lock_timeout: u64,
    #[serde(default)]
    touch_id_unlock: bool,
    #[serde(default)]
    ssh_confirm: bool,
    #[serde(default)]
    touch_id_ssh: bool,
}

/// What names the file of an account's vault.
#[derive(serde::Deserialize)]
struct VaultConfigJson {
    email: Option<String>,
    base_url: Option<String>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct PreferencesJson {
    // seconds; null leaves the clipboard alone
    clipboard_clear: Option<u64>,
    website_icons: bool,
    // these came later: older files take the defaults
    #[serde(default)]
    generator: Option<GeneratorJson>,
    #[serde(default)]
    menu_bar: Option<bool>,
    #[serde(default)]
    list_share: Option<f32>,
    #[serde(default)]
    sort: Option<SortJson>,
    #[serde(default)]
    window: Option<WindowJson>,
    #[serde(default)]
    dismissed_rbw: Option<OtherRbwJson>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct OtherRbwJson {
    path: PathBuf,
    version: Option<String>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct WindowJson {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    #[serde(default)]
    maximized: bool,
    #[serde(default)]
    display: Option<String>,
}

impl From<WindowJson> for WindowPlace {
    fn from(saved: WindowJson) -> Self {
        Self {
            x: saved.x,
            y: saved.y,
            width: saved.width,
            height: saved.height,
            maximized: saved.maximized,
            display: saved.display,
        }
    }
}

impl From<WindowPlace> for WindowJson {
    fn from(place: WindowPlace) -> Self {
        Self {
            x: place.x,
            y: place.y,
            width: place.width,
            height: place.height,
            maximized: place.maximized,
            display: place.display,
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum SortJson {
    Name,
    Modified,
    RecentlyUsed,
}

impl From<SortOrder> for SortJson {
    fn from(order: SortOrder) -> Self {
        match order {
            SortOrder::Name => SortJson::Name,
            SortOrder::Modified => SortJson::Modified,
            SortOrder::RecentlyUsed => SortJson::RecentlyUsed,
        }
    }
}

impl From<SortJson> for SortOrder {
    fn from(order: SortJson) -> Self {
        match order {
            SortJson::Name => SortOrder::Name,
            SortJson::Modified => SortOrder::Modified,
            SortJson::RecentlyUsed => SortOrder::RecentlyUsed,
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum GeneratorJson {
    Password {
        length: usize,
        characters: CharactersJson,
    },
    Passphrase {
        words: usize,
        // these came later: older files take rbw's own
        #[serde(default = "space")]
        separator: Option<char>,
        #[serde(default)]
        capitalize: bool,
        #[serde(default)]
        number: bool,
    },
}

fn space() -> Option<char> {
    Some(' ')
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum CharactersJson {
    All,
    NoSymbols,
    DigitsOnly,
    Unambiguous,
    Classes {
        uppercase: bool,
        lowercase: bool,
        digits: bool,
        symbols: bool,
        each_class: bool,
    },
}

impl From<GeneratorOptions> for GeneratorJson {
    fn from(options: GeneratorOptions) -> Self {
        match options {
            GeneratorOptions::Password { length, characters } => GeneratorJson::Password {
                length,
                characters: match characters {
                    Characters::All => CharactersJson::All,
                    Characters::NoSymbols => CharactersJson::NoSymbols,
                    Characters::DigitsOnly => CharactersJson::DigitsOnly,
                    Characters::Unambiguous => CharactersJson::Unambiguous,
                    Characters::Classes(classes) => CharactersJson::Classes {
                        uppercase: classes.uppercase,
                        lowercase: classes.lowercase,
                        digits: classes.digits,
                        symbols: classes.symbols,
                        each_class: classes.each_class,
                    },
                },
            },
            GeneratorOptions::Passphrase {
                words,
                separator,
                capitalize,
                number,
            } => GeneratorJson::Passphrase {
                words,
                separator,
                capitalize,
                number,
            },
        }
    }
}

impl From<GeneratorJson> for GeneratorOptions {
    fn from(json: GeneratorJson) -> Self {
        match json {
            GeneratorJson::Password { length, characters } => GeneratorOptions::Password {
                length,
                characters: match characters {
                    CharactersJson::All => Characters::All,
                    CharactersJson::NoSymbols => Characters::NoSymbols,
                    CharactersJson::DigitsOnly => Characters::DigitsOnly,
                    CharactersJson::Unambiguous => Characters::Unambiguous,
                    CharactersJson::Classes {
                        uppercase,
                        lowercase,
                        digits,
                        symbols,
                        each_class,
                    } => Characters::Classes(CharacterClasses {
                        uppercase,
                        lowercase,
                        digits,
                        symbols,
                        each_class,
                    }),
                },
            },
            GeneratorJson::Passphrase {
                words,
                separator,
                capitalize,
                number,
            } => GeneratorOptions::Passphrase {
                words,
                separator,
                capitalize,
                number,
            },
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct SshStatusJson {
    supported: bool,
    installed: bool,
    other_profiles: Vec<Option<String>>,
    running: bool,
    socket: PathBuf,
    ssh: SshJson,
}

#[derive(serde::Deserialize)]
struct SshJson {
    agent: String,
    socket: Option<PathBuf>,
}

/// [`SshAgentStatus`] without the keys.
struct SshServiceStatus {
    service: SshService,
    running: bool,
    socket: PathBuf,
    ssh_uses: SshUses,
}

impl From<SshStatusJson> for SshServiceStatus {
    fn from(status: SshStatusJson) -> Self {
        let service = if !status.supported {
            SshService::Unsupported
        } else if status.installed {
            SshService::Installed
        } else if let Some(other) = status.other_profiles.into_iter().next() {
            SshService::InstalledForOther(AccountId::new(other.unwrap_or_default()))
        } else {
            SshService::NotInstalled
        };
        let ssh_uses = match (status.ssh.agent.as_str(), status.ssh.socket) {
            ("rbw", _) => SshUses::Rbw,
            ("other", Some(socket)) => SshUses::Other(socket),
            ("none", _) => SshUses::None,
            _ => SshUses::Unknown,
        };
        Self {
            service,
            running: status.running,
            socket: status.socket,
            ssh_uses,
        }
    }
}

fn account_from(id: AccountId, status: StatusJson) -> Account {
    Account {
        id,
        email: status.user_email,
        server: json::server(status.server_url.as_deref()),
        state: match status.status.as_str() {
            "unlocked" => LockState::Unlocked,
            "locked" => LockState::Locked,
            _ => LockState::SignedOut,
        },
        touch_id_ready: status.touch_id,
        last_sync: status.last_sync.as_deref().and_then(json::parse_time),
        sync_error: status.sync_error.map(process::error_from),
    }
}

impl Backend for RbwBackend {
    fn accounts(&self) -> Result<Vec<Account>> {
        match self.rbw.json::<Vec<ProfileStatusJson>, _>(
            None,
            &["profiles", "--json", "--status"],
            None,
            Wait::Local,
        ) {
            Ok(profiles) => Ok(profiles
                .into_iter()
                .map(|profile| {
                    let id = AccountId::new(profile.profile.unwrap_or_default());
                    account_from(id, profile.status)
                })
                .collect()),
            // an rbw without --status
            Err(Error::InvalidItem(_)) => self.accounts_one_by_one(),
            Err(error) => Err(error),
        }
    }

    fn account(&self, account: &AccountId) -> Result<Account> {
        let status: StatusJson = self.json(account, &["status", "--json"], None, Wait::Local)?;
        Ok(account_from(account.clone(), status))
    }

    fn add_account(&self, server: &Server, email: &str) -> Result<AccountId> {
        let email = email.trim();
        let profiles = self.profiles()?;
        if let Some(existing) = profiles.iter().find(|profile| {
            profile
                .user_email
                .as_deref()
                .is_some_and(|known| known.eq_ignore_ascii_case(email))
                && json::server(profile.server_url.as_deref()) == *server
        }) {
            return Err(Error::AccountExists(AccountId::new(
                existing.profile.clone().unwrap_or_default(),
            )));
        }
        // the first account is the default profile, which the command line
        // uses without RBW_PROFILE
        let account = if profiles.iter().any(|profile| profile.profile.is_none()) {
            AccountId::for_email(email, |name| {
                profiles
                    .iter()
                    .any(|profile| profile.profile.as_deref() == Some(name))
            })
        } else {
            AccountId::default()
        };
        self.set_config(&account, "email", email)?;
        if let Some(base_url) = json::base_url(server) {
            self.set_config(&account, "base_url", base_url)?;
        }
        Ok(account)
    }

    fn sign_in(
        &self,
        account: &AccountId,
        password: &Secret,
        code: Option<&LoginCode>,
        watch: &SignInWatch,
    ) -> Result<()> {
        let method;
        let mut args = vec!["login", "--password-stdin"];
        // in the environment, which only this user can read, not in the
        // arguments, which every user sees
        let code = match code {
            Some(LoginCode::TwoStep {
                method: chosen,
                code,
            }) => {
                method = process::method_id(*chosen).to_string();
                args.extend(["--method", &method]);
                Some(code)
            }
            Some(LoginCode::NewDevice(code)) => Some(code),
            None => None,
        };
        if code.is_some() {
            args.push("--code-env");
        }
        let env: Vec<_> = code
            .map(|code| ("RBW_CODE", code.as_str()))
            .into_iter()
            .collect();
        let password = password.expose().as_bytes();
        Ok(self.rbw.sign_in(account, &args, password, &env, watch)?)
    }

    fn register_device(
        &self,
        account: &AccountId,
        client_id: &str,
        client_secret: &Secret,
    ) -> Result<()> {
        let env = [
            ("RBW_CLIENT_ID", client_id),
            ("RBW_CLIENT_SECRET", client_secret.expose()),
        ];
        match self.rbw.run_with_env(
            Some(account),
            &["register", "--api-key-env"],
            None,
            &env,
            Wait::Network,
        ) {
            Ok(_) => Ok(()),
            Err(failure) if failure.error == Error::WrongPassword => Err(Error::WrongApiKey),
            Err(failure) => Err(failure.error),
        }
    }

    fn send_email_code(
        &self,
        account: &AccountId,
        password: &Secret,
        watch: &SignInWatch,
    ) -> Result<()> {
        let args = ["login", "--password-stdin", "--method", "1", "--code", ""];
        let password = password.expose().as_bytes();
        match self.rbw.sign_in(account, &args, password, &[], watch) {
            Err(failure) if failure.code.as_deref() == Some("two_step_code_sent") => Ok(()),
            Err(failure) => Err(failure.error),
            Ok(()) => Err(Error::Other("rbw logged in without a code".into())),
        }
    }

    fn sign_out(&self, account: &AccountId) -> Result<()> {
        // which file it is, while the account is as it was
        let config: VaultConfigJson = self.json(account, &["config", "show"], None, Wait::Local)?;
        self.purge(account, &["purge"])?;
        let Some(email) = config.email else {
            return Ok(());
        };
        vault_file::remove_unfinished(&vault_file::vault_file(
            account,
            config.base_url.as_deref(),
            &email,
        )?)
    }

    fn remove_account(&self, account: &AccountId) -> Result<()> {
        // it deletes the folder the vault was in too
        self.purge(account, &["purge", "--all"])
    }

    fn unlock(&self, account: &AccountId, password: &Secret) -> Result<()> {
        self.run_with_secret(
            account,
            &["unlock", "--password-stdin"],
            password,
            Wait::Local,
        )
    }

    fn unlock_with_touch_id(&self, account: &AccountId) -> Result<()> {
        // Touch ID waits for the person
        self.run(account, &["unlock", "--touch-id"], Wait::Network)
    }

    fn lock(&self, account: &AccountId) -> Result<()> {
        self.run(account, &["lock"], Wait::Local)
    }

    fn sync(&self, account: &AccountId) -> Result<()> {
        self.run(account, &["sync"], Wait::Network)
    }

    fn items(&self, account: &AccountId) -> Result<ItemList> {
        let can_tell = self.rbw.version()?.since(WITH_LEFT_OUT);
        let says = self.says_left_out().contains(account);
        if says {
            match self.items_with_left_out(account, Wait::Local) {
                // as when an older rbw wrote the vault since, offline
                Err(error) if !is_closed(&error) => {}
                listed => return listed,
            }
        }
        let listed: Result<Vec<ItemJson>> =
            self.json(account, &["item", "list"], None, Wait::Local);
        match listed {
            Ok(items) => {
                let mut list = item_list(items);
                if can_tell {
                    list.left_out = None;
                }
                Ok(list)
            }
            // one damaged entry fails the whole list, but not this one
            Err(error) if can_tell && !is_closed(&error) && error != Error::Timeout => self
                .items_with_left_out(account, Wait::Local)
                .map_err(|_| error),
            Err(error) => Err(error),
        }
    }

    fn left_out(&self, account: &AccountId) -> Result<usize> {
        let list = if self.rbw.version()?.since(WITH_LEFT_OUT) {
            self.items_with_left_out(account, Wait::Network)?
        } else {
            self.items(account)?
        };
        Ok(list.left_out.unwrap_or_default())
    }

    fn item(&self, account: &AccountId, item: &ItemId) -> Result<Item> {
        self.item_json(account, item)?
            .item()
            .ok_or_else(|| Error::Other("the item is of a kind this version doesn't know".into()))
    }

    fn item_with_code(
        &self,
        account: &AccountId,
        item: &ItemId,
    ) -> Result<(Item, Option<VerificationCode>)> {
        let mut found: ItemJson = match self.json(
            account,
            &["item", "get", "--with-code", "--", &item.0],
            None,
            Wait::Local,
        ) {
            Ok(found) => found,
            // an rbw without --with-code: the item, then its code
            Err(Error::InvalidItem(_)) => return crate::item_then_code(self, account, item),
            Err(error) => return Err(error),
        };
        let code = found.totp_code.take().map(VerificationCode::from);
        let found = found.item().ok_or_else(|| {
            Error::Other("the item is of a kind this version doesn't know".into())
        })?;
        Ok((found, code))
    }

    fn unlock_item(&self, account: &AccountId, item: &ItemId, password: &Secret) -> Result<()> {
        self.run_with_secret(
            account,
            &["item", "unlock", "--password-stdin", "--", &item.0],
            password,
            Wait::Local,
        )
    }

    fn create_item(
        &self,
        account: &AccountId,
        data: &ItemData,
        favorite: bool,
    ) -> Result<ItemSummary> {
        let mut created = ItemJson::from_data(data);
        created.favorite = Some(favorite);
        self.save(account, &["item", "create"], &created)
    }

    fn edit_item(
        &self,
        account: &AccountId,
        item: &ItemId,
        data: &ItemData,
        favorite: Option<bool>,
    ) -> Result<ItemSummary> {
        // without an organization, rbw keeps the item in its own, and
        // refuses a read-only item itself
        let args = ["item", "edit", "--", &item.0];
        let mut edited = ItemJson::from_data(data);
        edited.id = Some(item.0.clone());
        edited.favorite = favorite;
        match self.save_or_fail(account, &args, &edited) {
            Ok(saved) => Ok(saved),
            // an rbw that reads no organization as moving the item out of
            // it: name the item's, which only the list knows without
            // fetching the item's secrets
            Err(failure) if failure.code.as_deref() == Some("unsupported") => {
                let current = self
                    .items(account)?
                    .items
                    .into_iter()
                    .find(|summary| summary.id == *item)
                    .ok_or(Error::NotFound)?;
                if !current.editable {
                    return Err(Error::ReadOnly);
                }
                if current.organization.is_none() {
                    return Err(failure.error);
                }
                edited.organization_id = current.organization;
                self.save(account, &args, &edited)
            }
            Err(failure) => Err(failure.error),
        }
    }

    fn delete_item(&self, account: &AccountId, item: &ItemId) -> Result<()> {
        self.run(account, &["item", "delete", "--", &item.0], Wait::Network)
    }

    fn set_favorite(&self, account: &AccountId, item: &ItemId, favorite: bool) -> Result<()> {
        let favorite = if favorite { "true" } else { "false" };
        self.json::<serde::de::IgnoredAny>(
            account,
            &["item", "favorite", "--", &item.0, favorite],
            None,
            Wait::Network,
        )
        .map(drop)
    }

    fn move_item(
        &self,
        account: &AccountId,
        item: &ItemId,
        folder: Option<&FolderId>,
    ) -> Result<()> {
        let mut args = vec!["item", "move", "--", &item.0];
        args.extend(folder.map(|folder| folder.0.as_str()));
        self.json::<serde::de::IgnoredAny>(account, &args, None, Wait::Network)
            .map(drop)
    }

    fn folders(&self, account: &AccountId) -> Result<Vec<Folder>> {
        let folders: Vec<json::FolderJson> =
            self.json(account, &["folder", "list"], None, Wait::Local)?;
        Ok(folders.into_iter().map(Folder::from).collect())
    }

    fn create_folder(&self, account: &AccountId, name: &str) -> Result<Folder> {
        let folder: json::FolderJson = self.json(
            account,
            &["folder", "create", "--", name],
            None,
            Wait::Network,
        )?;
        Ok(folder.into())
    }

    fn verification_code(&self, account: &AccountId, item: &ItemId) -> Result<VerificationCode> {
        let code: json::CodeJson =
            self.json(account, &["item", "code", "--", &item.0], None, Wait::Local)?;
        Ok(code.into())
    }

    fn website_icon(&self, account: &AccountId, item: &ItemSummary) -> Result<Option<WebsiteIcon>> {
        let since = self.icons.now();
        if !self.website_icons_on()? {
            return Ok(None);
        }
        let Some(host) = icon::icon_host(item) else {
            return Ok(None);
        };
        if let Some(cached) = self.icons.get(account, &host) {
            return Ok(cached);
        }
        let icon = match self
            .rbw
            .run(Some(account), &["icon", "--", &host], None, Wait::Network)
        {
            // a web page, an SVG or an oversized image counts as no icon
            Ok(bytes) => WebsiteIcon::from_server(&bytes),
            Err(failure) if failure.error == Error::NotFound => None,
            Err(failure) => return Err(failure.error),
        };
        self.icons.put(account, &host, icon.as_ref(), since);
        Ok(icon)
    }

    fn cached_website_icon(
        &self,
        account: &AccountId,
        item: &ItemSummary,
    ) -> Result<Option<Option<WebsiteIcon>>> {
        if !self.website_icons_on()? {
            return Ok(Some(None));
        }
        Ok(match icon::icon_host(item) {
            Some(host) => self.icons.get(account, &host),
            None => Some(None),
        })
    }

    fn cached_website_icon_host(
        &self,
        account: &AccountId,
        host: &str,
    ) -> Result<Option<Option<WebsiteIcon>>> {
        if !self.website_icons_on()? {
            return Ok(Some(None));
        }
        Ok(match icon::host_from_uri(host) {
            Some(host) => self.icons.get(account, &host),
            None => Some(None),
        })
    }

    fn generate(&self, options: &GeneratorOptions) -> Result<Secret> {
        if !options.makes_anything() {
            return Err(Error::Other("these options make nothing".into()));
        }
        let flags = |flags: &[(bool, &str)]| {
            flags
                .iter()
                .filter(|(set, _)| *set)
                .map(|(_, flag)| flag.to_string())
                .collect::<Vec<_>>()
        };
        let (length, flags) = match *options {
            GeneratorOptions::Password { length, characters } => (
                length,
                match characters {
                    Characters::All => vec![],
                    Characters::NoSymbols => flags(&[(true, "--no-symbols")]),
                    Characters::DigitsOnly => flags(&[(true, "--only-numbers")]),
                    Characters::Unambiguous => flags(&[(true, "--nonconfusables")]),
                    Characters::Classes(classes) => flags(&[
                        (!classes.uppercase, "--no-uppercase"),
                        (!classes.lowercase, "--no-lowercase"),
                        (!classes.digits, "--no-numbers"),
                        (!classes.symbols, "--no-symbols"),
                        (classes.each_class, "--each-class"),
                    ]),
                },
            ),
            GeneratorOptions::Passphrase {
                words,
                separator,
                capitalize,
                number,
            } => {
                let mut args = flags(&[
                    (true, "--diceware"),
                    (capitalize, "--capitalize"),
                    (number, "--include-number"),
                ]);
                // rbw separates the words with a space unless told otherwise
                if separator != Some(' ') {
                    args.push("--separator".to_string());
                    args.push(separator.map(String::from).unwrap_or_default());
                }
                (words, args)
            }
        };
        let length = length.to_string();
        let mut args = vec!["generate", &length];
        args.extend(flags.iter().map(String::as_str));
        let output = self.rbw.run(None, &args, None, Wait::Local)?;
        let text = std::str::from_utf8(&output)
            .map_err(|_| Error::Other("rbw generated something that isn't text".into()))?;
        Ok(Secret::new(text.trim_end_matches('\n')))
    }

    fn account_settings(&self, account: &AccountId) -> Result<AccountSettings> {
        let config: ConfigJson = self.json(account, &["config", "show"], None, Wait::Local)?;
        Ok(AccountSettings {
            lock_timeout: Duration::from_secs(config.lock_timeout),
            touch_id: cfg!(target_os = "macos").then_some(config.touch_id_unlock),
            ssh_confirm: config.ssh_confirm || config.touch_id_ssh,
        })
    }

    fn set_account_settings(&self, account: &AccountId, settings: &AccountSettings) -> Result<()> {
        let current = self.account_settings(account)?;
        let seconds = settings.lock_timeout.as_secs();
        if seconds == 0 {
            return Err(Error::Other(
                "the lock timeout must be at least a second".into(),
            ));
        }
        if seconds != current.lock_timeout.as_secs() {
            self.set_config(account, "lock_timeout", &seconds.to_string())?;
        }
        if settings.touch_id != current.touch_id {
            let enabled = settings.touch_id.ok_or(Error::TouchIdUnavailable)?;
            self.set_config(account, "touch_id_unlock", &enabled.to_string())?;
        }
        if settings.ssh_confirm != current.ssh_confirm {
            self.set_config(account, "ssh_confirm", &settings.ssh_confirm.to_string())?;
        }
        Ok(())
    }

    fn preferences(&self) -> Result<Preferences> {
        let _held = self.lock_preferences();
        let preferences = self.read_preferences()?;
        self.remember_website_icons(preferences.website_icons);
        Ok(preferences)
    }

    fn set_preferences(&self, preferences: &Preferences) -> Result<()> {
        let saved = PreferencesJson {
            clipboard_clear: preferences.clipboard_clear.map(|clear| clear.as_secs()),
            website_icons: preferences.website_icons,
            generator: Some(preferences.generator.into()),
            menu_bar: Some(preferences.menu_bar),
            list_share: preferences.list_share,
            sort: Some(preferences.sort.into()),
            window: preferences.window.clone().map(Into::into),
            dismissed_rbw: preferences.dismissed_rbw.clone().map(|other| OtherRbwJson {
                path: other.path,
                version: other.version,
            }),
        };
        {
            let _held = self.lock_preferences();
            write_json(&self.preferences, &saved)
                .map_err(|error| Error::Other(format!("can't save the preferences: {error}")))?;
            self.remember_website_icons(preferences.website_icons);
        }
        // the preferences are saved: icons left behind are only a cache,
        // which a later change of the preference clears again
        if !preferences.website_icons {
            let _ = self.icons.clear();
        }
        Ok(())
    }

    fn recent_items(&self, account: &AccountId) -> Result<Vec<ItemId>> {
        let _held = self
            .recent_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut recent = self.read_recent()?;
        Ok(recent
            .remove(account.profile())
            .unwrap_or_default()
            .into_iter()
            .map(ItemId)
            .collect())
    }

    fn item_used(&self, account: &AccountId, item: &ItemId) -> Result<()> {
        self.change_recent(|recent| {
            let items = recent.entry(account.profile().to_string()).or_default();
            items.retain(|known| *known != item.0);
            items.insert(0, item.0.clone());
            items.truncate(RECENT);
        })
    }

    fn ssh_agent(&self, account: &AccountId) -> Result<SshAgentStatus> {
        let status = self.ssh_service_status(account)?;
        let keys = self.ssh_keys(account)?;
        Ok(SshAgentStatus {
            service: status.service,
            running: status.running,
            socket: status.socket,
            ssh_uses: status.ssh_uses,
            keys,
        })
    }

    fn ssh_service(&self, account: &AccountId) -> Result<SshService> {
        Ok(self.ssh_service_status(account)?.service)
    }

    fn install_ssh_agent(&self, account: &AccountId) -> Result<SshAgentStatus> {
        if self.rbw.is_transient() {
            return Err(Error::AppNotInstalled);
        }
        match self.ssh_service_status(account)?.service {
            SshService::Unsupported => return Err(Error::SshAgentUnsupported),
            SshService::InstalledForOther(other) => {
                return Err(Error::SshAgentInstalledForOther(other));
            }
            SshService::Installed | SshService::NotInstalled => {}
        }
        self.run(account, &["ssh-agent", "install"], Wait::Local)?;
        self.ssh_agent(account)
    }

    fn uninstall_ssh_agent(&self, account: &AccountId) -> Result<SshAgentStatus> {
        if self.ssh_service_status(account)?.service == SshService::Installed {
            self.run(account, &["ssh-agent", "uninstall"], Wait::Local)?;
        }
        self.ssh_agent(account)
    }

    fn rbw_version(&self) -> Result<String> {
        Ok(self.rbw.version()?.text.clone())
    }

    fn command_line_tool(&self) -> Result<Option<CommandLineTool>> {
        Ok(self.command_line.as_ref().map(Link::status))
    }

    fn set_command_line_tool(&self, on: bool) -> Result<CommandLineTool> {
        let link = self
            .command_line
            .as_ref()
            .ok_or_else(|| Error::Other("this build has no rbw of its own to link".into()))?;
        #[cfg(target_os = "macos")]
        let elevate: Option<command_line::Elevate> = Some(&command_line::as_administrator);
        #[cfg(not(target_os = "macos"))]
        let elevate: Option<command_line::Elevate> = None;
        if on {
            if self.rbw.is_transient() {
                return Err(Error::AppNotInstalled);
            }
            link.turn_on(elevate)?;
        } else {
            link.turn_off(elevate)?;
        }
        Ok(link.status())
    }

    fn other_rbw(&self) -> Result<Option<OtherRbw>> {
        let Some(own) = self.rbw.own() else {
            return Ok(None);
        };
        let Some(path) = command_line::first_other(command_line::terminal_folders(&self.home), own)
        else {
            return Ok(None);
        };
        let own = self.rbw.version()?;
        // one that can't say its version is no rbw-ng
        let other = Rbw::at(path.clone());
        let version = other.version().ok();
        if version.is_some_and(|version| version.same_release(own)) {
            return Ok(None);
        }
        Ok(Some(OtherRbw {
            path,
            version: version.and_then(|version| version.rbw_ng().map(str::to_string)),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A backend whose files are in `dir` and whose rbw is a shell script.
    fn scripted(dir: &Path, script: &str) -> RbwBackend {
        private_dir(dir).unwrap();
        let rbw = dir.join("rbw");
        // written by another process: a test that starts one meanwhile
        // would hold the file open for writing, and it couldn't be run
        let written = std::process::Command::new("/bin/sh")
            .args(["-c", r#"printf '%s' "$1" >"$0" && chmod 700 "$0""#])
            .arg(&rbw)
            .arg(format!(
                "#!/bin/sh\nset -e\ncd '{}'\n{script}",
                dir.display()
            ))
            .status()
            .unwrap();
        assert!(written.success());
        RbwBackend {
            rbw: Rbw::at(rbw),
            home: dir.to_path_buf(),
            command_line: None,
            preferences: dir.join("preferences.json"),
            recent: dir.join("recent.json"),
            recent_lock: Mutex::new(()),
            preferences_lock: Mutex::new(()),
            website_icons: AtomicU8::new(ICONS_ON),
            icons: IconCache::new(dir.join("icons")),
            says_left_out: Mutex::default(),
        }
    }

    #[test]
    fn signing_out_forgets_the_use_of_the_account_before_and_after() {
        let dir = std::env::temp_dir().join(format!("rbw-desktop-forget-{}", std::process::id()));
        // rbw says what is there while it purges, and more comes meanwhile
        let backend = scripted(
            &dir,
            r#"case "$1" in
            config) echo '{"email": null, "base_url": null}' ;;
            purge)
                cat recent.json >seen
                ls icons >>seen
                cp used.json recent.json
                mkdir -p icons/default
                : >icons/default/example.com.miss
                if [ -e fails ]; then exit 1; fi
                ;;
            esac"#,
        );
        let (id, other) = (AccountId::default(), AccountId::new("work"));
        let item = ItemId("1".into());
        let use_both = || {
            for account in [&id, &other] {
                backend.item_used(account, &item).unwrap();
                backend
                    .icons
                    .put(account, "example.com", None, backend.icons.now());
            }
        };
        type Leave = fn(&RbwBackend, &AccountId) -> Result<()>;
        let leave: [Leave; 2] = [RbwBackend::sign_out, RbwBackend::remove_account];
        for leave in leave {
            use_both();
            std::fs::copy(dir.join("recent.json"), dir.join("used.json")).unwrap();
            leave(&backend, &id).unwrap();
            let seen = std::fs::read_to_string(dir.join("seen")).unwrap();
            assert!(seen.contains("work") && !seen.contains("\"\""), "{seen}");
            assert!(!seen.contains("default"), "{seen}");
            assert_eq!(backend.recent_items(&id).unwrap(), vec![]);
            assert_eq!(backend.icons.get(&id, "example.com"), None);
            // the other account's stay
            assert_eq!(backend.recent_items(&other).unwrap(), vec![item.clone()]);
            assert_eq!(backend.icons.get(&other, "example.com"), Some(None));
        }
        std::fs::write(dir.join("fails"), "").unwrap();
        assert!(backend.sign_out(&id).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// An rbw whose version is in `version`, which notes the lists it is
    /// asked for in `asked`, and fails as `plain` and `option` say.
    fn listing(name: &str, version: &str) -> (PathBuf, RbwBackend) {
        let dir =
            std::env::temp_dir().join(format!("rbw-desktop-list-{name}-{}", std::process::id()));
        let backend = scripted(
            &dir,
            r#"fails() { if [ -e "$1" ]; then cat "$1" >&2; exit 1; fi; }
            items='{"id":"1","type":2,"name":"Note"},{"id":"2","type":99,"name":"New kind"}'
            keys='{"id":"4","type":5,"name":"Laptop","sshKey":{"keyFingerprint":"SHA256:x"}}'
            case "$*" in
            --version) echo "rbw-ng $(cat version)" ;;
            "item list --type ssh-key") echo keys >>asked; fails plain; echo "[$keys]" ;;
            "item list --with-left-out --type ssh-key")
                echo keys-option >>asked
                fails option
                echo "{\"items\":[$keys],\"leftOut\":[{\"id\":\"3\",\"type\":5,\"code\":\"other\"}]}"
                ;;
            "item list") echo plain >>asked; fails plain; echo "[$items]" ;;
            "item list --with-left-out")
                echo option >>asked
                fails option
                echo "{\"items\":[$items],\"leftOut\":[{\"id\":\"3\",\"type\":null,\"code\":\"unsupported\"}]}"
                ;;
            esac"#,
        );
        std::fs::write(dir.join("version"), version).unwrap();
        (dir, backend)
    }

    /// The lists `rbw` was asked for since the last time.
    fn asked(dir: &Path) -> String {
        let asked = std::fs::read_to_string(dir.join("asked")).unwrap_or_default();
        std::fs::remove_file(dir.join("asked")).ok();
        asked.replace('\n', " ").trim().to_string()
    }

    fn fails_with(dir: &Path, list: &str, code: &str) {
        let error = format!(r#"{{"code":"{code}","message":"m"}}"#);
        std::fs::write(dir.join(list), error).unwrap();
    }

    #[test]
    fn a_save_sends_the_star_along() {
        let dir = std::env::temp_dir().join(format!("rbw-desktop-star-{}", std::process::id()));
        let backend = scripted(
            &dir,
            r#"echo "$1 $2 $(cat)" >>sent; echo '{"id":"1","type":2,"name":"Note"}'"#,
        );
        let (id, item) = (AccountId::default(), ItemId("1".into()));
        let data = ItemData::new(crate::ItemKind::SecureNote);
        backend.create_item(&id, &data, true).unwrap();
        backend.edit_item(&id, &item, &data, Some(false)).unwrap();
        backend.edit_item(&id, &item, &data, None).unwrap();
        let sent = std::fs::read_to_string(dir.join("sent")).unwrap();
        let sent: Vec<_> = sent.lines().collect();
        assert_eq!(sent.len(), 3, "{sent:?}");
        assert!(sent[0].starts_with("item create ") && sent[0].contains(r#""favorite":true"#));
        assert!(sent[1].starts_with("item edit ") && sent[1].contains(r#""favorite":false"#));
        // one that wasn't touched may have changed elsewhere
        assert!(!sent[2].contains("favorite"), "{}", sent[2]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn what_the_list_leaves_out_comes_after_the_list() {
        let (dir, backend) = listing("new", "1.23.0");
        let id = AccountId::default();
        // at first the plain list, which never waits for the server
        let list = backend.items(&id).unwrap();
        assert_eq!((list.items.len(), list.left_out), (1, None));
        assert_eq!(asked(&dir), "plain");
        // offline, with a vault from before: the list stays quick
        fails_with(&dir, "option", "network");
        assert_eq!(backend.left_out(&id), Err(Error::Offline));
        assert_eq!(backend.items(&id).unwrap().left_out, None);
        assert_eq!(asked(&dir), "option plain");
        // once the vault can tell, one call gives both: the entry rbw left
        // out and the one of a kind only rbw knows
        std::fs::remove_file(dir.join("option")).unwrap();
        assert_eq!(backend.left_out(&id), Ok(2));
        let list = backend.items(&id).unwrap();
        assert_eq!((list.items.len(), list.left_out), (1, Some(2)));
        assert_eq!(asked(&dir), "option option");
        // for this account only
        assert_eq!(
            backend.items(&AccountId::new("work")).unwrap().left_out,
            None
        );
        assert_eq!(asked(&dir), "plain");
        // it no longer can, as when an older rbw wrote the vault: the list
        // still shows, and at once the next time
        fails_with(&dir, "option", "network");
        assert_eq!(backend.items(&id).unwrap().left_out, None);
        assert_eq!(backend.items(&id).unwrap().left_out, None);
        assert_eq!(asked(&dir), "option plain plain");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_damaged_entry_no_longer_hides_the_others() {
        let (dir, backend) = listing("damaged", "1.23.0");
        let id = AccountId::default();
        fails_with(&dir, "plain", "other");
        let list = backend.items(&id).unwrap();
        assert_eq!((list.items.len(), list.left_out), (1, Some(2)));
        assert_eq!(asked(&dir), "plain option");
        // when that fails too, the error is the list's own
        let work = AccountId::new("work");
        fails_with(&dir, "option", "network");
        assert_eq!(backend.items(&work), Err(Error::Other("m".into())));
        asked(&dir);
        // a closed vault is asked once
        fails_with(&dir, "plain", "locked");
        assert_eq!(backend.items(&work), Err(Error::Locked));
        assert_eq!(asked(&dir), "plain");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_damaged_ssh_key_no_longer_hides_the_others() {
        let (dir, backend) = listing("keys", "1.23.0");
        let id = AccountId::default();
        let names = || {
            let keys = backend.ssh_keys(&id)?.unwrap_or_default();
            Ok(keys.into_iter().map(|key| key.name).collect::<Vec<_>>())
        };
        fails_with(&dir, "plain", "other");
        // whether the option would sync first isn't known yet
        assert_eq!(names(), Err(Error::Other("m".into())));
        assert_eq!(asked(&dir), "keys");
        // the vault shows, which finds out that it doesn't
        backend.items(&id).unwrap();
        asked(&dir);
        assert_eq!(names(), Ok(vec!["Laptop".into()]));
        assert_eq!(asked(&dir), "keys-option");
        // it would again, as when an older rbw wrote the vault since: the
        // plain list, at once the next time
        std::fs::remove_file(dir.join("plain")).unwrap();
        fails_with(&dir, "option", "network");
        assert_eq!(names(), Ok(vec!["Laptop".into()]));
        assert_eq!(names(), Ok(vec!["Laptop".into()]));
        assert_eq!(asked(&dir), "keys-option keys keys");
        // a closed vault is asked once, and has no keys to tell
        std::fs::remove_file(dir.join("option")).unwrap();
        backend.left_out(&id).unwrap();
        asked(&dir);
        fails_with(&dir, "option", "locked");
        assert_eq!(backend.ssh_keys(&id), Ok(None));
        assert_eq!(asked(&dir), "keys-option");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_older_rbw_is_never_asked_what_it_leaves_out() {
        let (dir, backend) = listing("old", "1.22.1");
        let id = AccountId::default();
        let list = backend.items(&id).unwrap();
        // what it lists of a kind this version doesn't know still counts
        assert_eq!((list.items.len(), list.left_out), (1, Some(1)));
        assert_eq!(backend.left_out(&id), Ok(1));
        assert_eq!(asked(&dir), "plain plain");
        // nor for its SSH keys, of which a damaged one still fails the list
        assert_eq!(backend.ssh_keys(&id).unwrap().unwrap().len(), 1);
        fails_with(&dir, "plain", "other");
        assert_eq!(backend.ssh_keys(&id), Err(Error::Other("m".into())));
        assert_eq!(asked(&dir), "keys keys");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_icon_that_comes_after_the_sign_out_is_not_kept() {
        let dir = std::env::temp_dir().join(format!("rbw-desktop-late-{}", std::process::id()));
        let backend = scripted(
            &dir,
            r#"case "$1" in
            config) echo '{"email": null, "base_url": null}' ;;
            icon)
                : >asked
                while ! [ -e answer ]; do sleep 0.02; done
                printf '\211PNG\r\n\032\n\0\0\0\015IHDR\0\0\0\020\0\0\0\020'
                ;;
            esac"#,
        );
        let id = AccountId::default();
        let fake = crate::FakeBackend::new();
        let account = fake.accounts().unwrap().remove(0).id;
        fake.unlock(&account, &crate::FakeBackend::PASSWORD.into())
            .unwrap();
        let item = fake
            .items(&account)
            .unwrap()
            .items
            .into_iter()
            .find(|item| icon::icon_host(item).is_some())
            .unwrap();
        std::thread::scope(|scope| {
            let loading = scope.spawn(|| backend.website_icon(&id, &item));
            while !dir.join("asked").exists() {
                std::thread::sleep(Duration::from_millis(5));
            }
            backend.sign_out(&id).unwrap();
            std::fs::write(dir.join("answer"), "").unwrap();
            assert!(loading.join().unwrap().unwrap().is_some());
        });
        assert!(!dir.join("icons").join("default").exists());
        // one asked for from then on is kept
        assert!(backend.website_icon(&id, &item).unwrap().is_some());
        assert!(dir.join("icons").join("default").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_folders_are_named_after_the_app_id() {
        assert_eq!(APP_ID_PARTS.join("."), crate::APP_ID);
        // directories' name on Linux
        let linux = APP_ID_PARTS[2].to_lowercase();
        assert_eq!(linux, "rbwdesktop");
        assert!(!linux.starts_with("rbw-"));
    }

    #[test]
    fn the_windows_place_comes_back_as_it_was_saved() {
        let place = WindowPlace {
            x: -1280.,
            y: 24.5,
            width: 900.,
            height: 600.,
            maximized: false,
            display: Some("37D8832A-2D66-02CA-B9F7-8F30A301B230".into()),
        };
        let json = serde_json::to_string(&WindowJson::from(place.clone())).unwrap();
        let back: WindowJson = serde_json::from_str(&json).unwrap();
        assert_eq!(WindowPlace::from(back), place);
        // saved before the display was
        let before: WindowJson =
            serde_json::from_str(r#"{"x": 0, "y": 0, "width": 900, "height": 600}"#).unwrap();
        assert_eq!(WindowPlace::from(before).display, None);
        let older: PreferencesJson =
            serde_json::from_str(r#"{"clipboard_clear": 30, "website_icons": true}"#).unwrap();
        assert!(older.window.is_none());
    }

    #[test]
    fn preferences_from_before_the_generator_take_its_defaults() {
        let saved: PreferencesJson =
            serde_json::from_str(r#"{"clipboard_clear": 30, "website_icons": false}"#).unwrap();
        assert!(saved.generator.is_none() && saved.menu_bar.is_none());
        for characters in [
            Characters::Unambiguous,
            Characters::Classes(CharacterClasses {
                uppercase: true,
                lowercase: false,
                digits: false,
                symbols: true,
                each_class: true,
            }),
        ] {
            let options = GeneratorOptions::Password {
                length: 12,
                characters,
            };
            let json = serde_json::to_string(&GeneratorJson::from(options)).unwrap();
            let back: GeneratorJson = serde_json::from_str(&json).unwrap();
            assert_eq!(GeneratorOptions::from(back), options);
        }
    }

    #[test]
    fn passphrases_keep_their_options_and_older_ones_take_rbws() {
        let older: GeneratorJson =
            serde_json::from_str(r#"{"kind": "passphrase", "words": 6}"#).unwrap();
        assert_eq!(
            GeneratorOptions::from(older),
            GeneratorOptions::passphrase(6)
        );
        for separator in [None, Some('-')] {
            let options = GeneratorOptions::Passphrase {
                words: 5,
                separator,
                capitalize: true,
                number: true,
            };
            let json = serde_json::to_string(&GeneratorJson::from(options)).unwrap();
            let back: GeneratorJson = serde_json::from_str(&json).unwrap();
            assert_eq!(GeneratorOptions::from(back), options);
        }
    }

    #[test]
    fn the_apps_folders_are_no_rbw_profiles() {
        let dirs = app_dirs().unwrap();
        for dir in [dirs.config_dir(), dirs.cache_dir()] {
            let name = dir.file_name().unwrap().to_str().unwrap();
            assert!(name != "rbw" && !name.starts_with("rbw-"), "{name}");
        }
    }
}
