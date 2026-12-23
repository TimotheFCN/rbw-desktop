# Changelog

## [Unreleased]

## [0.4.0] - 2026-12-23

### Added

* When the vault hasn't synced for a day, the sidebar says when it last did
  and why it doesn't any more, and so does Settings, Accounts. The app tries
  again by itself first, and goes on trying every five minutes.
* The sign-in of an account whose login the server ended says so.
* Signing in through an organization's page (SSO) shows the page's address,
  to open or copy when no browser opens, and can be canceled.
* A signed-out account can be removed from this computer, with its settings
  and its SSH agent, from Settings, Accounts or the account menu.
* When the server refuses a sign-in or a change and says why, such as notes
  that are too long, the app shows its reason. It only said "The server
  refused the request."
* When the vault holds items the app can't show, such as damaged ones, the
  sidebar says how many, and to try the web vault.
* When files were added to an item on another device while it was being
  saved, and may no longer open, the app says to check them before deleting
  anything.

### Changed

* Sign Out keeps the account in the list, with its settings, and only
  removes its vault. It used to delete everything, also what only the
  command line can set, such as an organization's sign-in (SSO).
* Bundles rbw-ng 1.24.0. SOCKS5 proxies work, from the usual variables
  (`ALL_PROXY`, `HTTPS_PROXY`, `HTTP_PROXY`). One of these that names a proxy
  that can't be used now keeps the app from the server; it was ignored, and
  the app connected without a proxy.
* With the command line tool turned on, `rbw attachment` lists, downloads,
  adds and removes attachments, and a name that matches both an entry of
  yours and one shared through an organization now fails as ambiguous, where
  `rbw` could pick the shared one.

### Fixed

* In dark mode, icons in menus, such as the plus and the checkmark of the
  account menu, are no longer black, nor is the account menu's text dimmed
  on the sign-in and lock screens.
* A vault locked elsewhere, such as by `rbw lock` or by its timeout, locks
  in the window after about two seconds at most rather than four, and at
  once when the window comes to the front or someone starts typing in the
  search. What was typed until then, such as the master password, stood
  there in clear text.
* The menu bar panel opens with the item used last in the first row. It
  could show an older order for a moment, in which Return copied from the
  wrong item. While it is open, its rows no longer change places.
* Signing out no longer leaves on this computer a website's icon that was
  still being fetched or, when the app quits right after, the icons and the
  ids of the items used last.
* One item in the encryption format of very old accounts no longer keeps
  the whole vault from loading, nor does a damaged one. That item is left
  out of the list.
* A new item marked as a favorite is saved with its star at once. When only
  the star failed, the sheet stayed open with the item already saved, and
  Save again created a second one. An edit and its star are saved at once
  too, so the star is no longer lost when the app then fails to sync.
* Changes that the app and the command line saved at the same moment could
  undo each other, and in rare cases sign the account out.
* When the server's answer to a new item never came, Save again could create
  a second one, as the first may have been saved. The app now looks for it
  on the server first, and saves to it what was changed since.
* One damaged SSH key no longer keeps Settings, SSH Agent from showing the
  others and from setting up the agent.
* The SSH agent signs with ECDSA keys, and no longer offers security keys
  (`sk-` types) kept in the vault, which it can't sign with.
* An SSO login that the browser never finishes gives up after 10 minutes.
  The app no longer gives up on it after two.
* When the emailed code that verifies a new computer has expired, a link
  on that step emails a new one. Bitwarden's codes work for five minutes, and
  the app only said that the code wasn't right. The link for a two-step
  code by email also comes back after a refused code.

## [0.3.0] - 2026-12-19

### Changed

* Bundles rbw-ng 1.21.0, which works with Bitwarden's V2 account
  encryption. All new bitwarden.com accounts use it, and 0.2.0 couldn't
  log in to them.

### Fixed

* An item that changed on another device while it was being read asks for
  a sync, instead of showing "Something went wrong."
* `RBW_*` variables from your session no longer reach the app's `rbw`. With
  `RBW_UNLOCK=device` set, a locked vault waited for device approval
  instead of asking for the master password.

## [0.2.0] - 2026-12-02

### Fixed

* With rbw-ng 1.20.0, a save that reached the server while rbw
  couldn't refresh its local copy closes the editor and syncs, instead of
  leaving it open, where saving again would add a second item. An edit that
  rbw can't check for a newer change (no revision date before the first
  sync with rbw-ng 1.19) asks for a sync, as a conflict does.

## [0.1.0] - 2026-11-26

Security hardening, faster syncs and polls with rbw-ng 1.19.0, and smoother
rendering across large vaults.

### Security

* Mark copied secrets as concealed and transient on the macOS pasteboard so
  clipboard managers and Universal Clipboard skip them, wipe clipboard
  readback buffers, and clear generated passwords on lock.
* Copy Secure Notes as secrets (auto-cleared after the configured delay and on
  lock), mask notes in cached item shapes, and drop cached vault views and
  item shapes immediately on lock or account switch.
* Require master-password reprompt before deleting protected items and expire
  item reprompts after 120 seconds of idle time.
* Tighten config and session directory/file permissions (`0700` / `0600`), use
  unique atomic writes for JSON files, harden website icon fetching against
  private addresses and oversized files, and reject control characters and
  whitespace in URLs opened from items.
* Fix `rbw` non-interactive status polls overwriting the agent's interactive
  environment, keeping SSH agent confirmation prompts working while
  Fastwarden is open.

### Performance & Reliability

* Use `rbw profiles --status`, `rbw item get --with-code`, and
  `rbw item list --type` from rbw-ng 1.19.0, coalesce overlapping status polls,
  and cache the vault snapshot for instant frame-0 menu bar panel opens.
* Keep scrolling, hovering, and searching under 16 ms per frame on 5,000-item
  vaults: isolated TOTP countdown updates, precomputed sidebar counts and
  search blobs, host-keyed icon caching, lazy popovers and Settings pages,
  and gap-free list pointer tracking.
* Make startup backend discovery non-blocking with loading placeholders,
  serialize preference saves, and fix subprocess timeout hangs.

## [0.0.1] - 2026-11-25

The first release, for macOS 12 or later and Linux, with rbw-ng 1.19.0
inside.

* Several accounts side by side, on bitwarden.com, bitwarden.eu or your own
  server, with two-step login and new device codes.
* Logins, cards, identities, notes and SSH keys to search, sort, copy,
  create, edit, move and delete. Verification codes count down.
* A generator for passwords, passphrases and PINs.
* A menu bar item, or a tray item on Linux, with the items used last and
  the generator. It keeps the app running once its windows are closed, and
  out of the Dock on macOS.
* Unlock with Touch ID on a Mac that has it.
* rbw's SSH agent, set up as a login service from Settings.
* The `rbw` command line tool, put on `PATH` from Settings.
