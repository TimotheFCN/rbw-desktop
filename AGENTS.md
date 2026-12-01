# Working on rbw-desktop

Fastwarden (`rbw-desktop` in code) bundles `rbw` and `rbw-agent` from its
sibling repository, [rbw-ng](https://github.com/TimotheFCN/rbw-ng). The
app's code, its patterns and its GPUI pitfalls are in
[docs/DEVELOPMENT.md](docs/DEVELOPMENT.md); what it is for is in
[docs/PRODUCT.md](docs/PRODUCT.md).

## The pinned rbw-ng

`packaging/rbw-ng.env` names the rbw-ng that packages bundle and CI tests
against: `RBW_NG_VERSION`, a release, and `RBW_NG_REV`, its commit.

- `tools/e2e` and the packaging scripts build that commit, fetched into
  `target/rbw-ng-src`, so they work the same in any checkout or worktree.
- `RBW_NG=path/to/rbw-ng` uses that checkout instead, for a change to both
  at once. They say when it isn't at the pinned commit.
- `tools/bump-rbw-ng` pins rbw-ng's latest release, `tools/bump-rbw-ng
  1.20.0` a release, `tools/bump-rbw-ng COMMIT` any commit, such as one of
  an rbw-ng pull request. `--required` also raises `REQUIRED_RBW` in
  `crates/core/src/rbw.rs`, the oldest rbw the app accepts.
- `tools/check-rbw-ng-pin --lint | --pr | --merge | --release` checks the
  pin, as CI does.

Three rules, which CI enforces:

1. A pull request may pin any commit of rbw-ng, so that a pair of pull
   requests can be tested together. Every job runs, but `ci-ok` fails until
   the commit is on rbw-ng's main.
2. Main pins a commit of rbw-ng's main.
3. A release pins a published rbw-ng release: `RBW_NG_REV` is the commit of
   tag `RBW_NG_VERSION`.

For a change that needs rbw-ng: open the rbw-ng pull request, pin its
commit here with `tools/bump-rbw-ng COMMIT`, and once rbw-ng merges, pin
its main's commit (or its next release) before merging here.

## Before a pull request

```sh
cargo fmt
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --workspace
tools/check-macos -- -D warnings   # the macOS code, from Linux
tools/e2e                          # after any change to how the app calls rbw
tools/shot --theme macos-dark vault out.png   # after any visual change: both looks, light and dark
```

Add a line under `## [Unreleased]` in `CHANGELOG.md` for anything a user
would notice. Git merges the changelog's lines from both sides
(`.gitattributes`), so read it after a merge.

## CI

`ci-ok` is the one check main requires. On a pull request, it lets through a
macOS job that shows `cancelled` without having started (no runner), with a
warning that macOS wasn't tested — re-run the workflow once before merging so
macOS is tested. A macOS job that started and was cancelled or timed out is a
real failure, and pushes to `main` and releases always require macOS to pass.

## Releases

```sh
tools/release 0.2.0
```

checks that the tree is clean, that the changelog has something unreleased
and that rbw-ng is pinned at a published release, then sets the version,
dates the changelog section and adds the AppStream release. It commits and
pushes nothing, and prints the commands for the pull request and the tag.
The tag starts `.github/workflows/release.yaml`, which drafts the GitHub
release and publishes it, with the Homebrew cask, once approved in the
`release` environment.
