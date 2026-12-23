//! Running `rbw`: one short process per call, for one profile, with
//! secrets on stdin and errors as JSON on stderr.

use std::ffi::OsStr;
use std::io::{Read, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use zeroize::Zeroizing;

use crate::{AccountId, Error, REQUIRED_RBW, Result, SignInWatch, SsoPage, TwoStepMethod};

/// Overrides where to find `rbw`: the path of the binary.
pub const RBW_ENV: &str = "RBW_DESKTOP_RBW";

/// The variables `rbw` reads (see rbw-ng's docs/scripting.md). The app
/// sets the ones it needs for each call and clears the others; `RBW_AGENT`
/// stays cleared because `rbw` must start the `rbw-agent` beside it.
const RBW_VARIABLES: [&str; 10] = [
    "RBW_AGENT",
    "RBW_CLIENT_ID",
    "RBW_CLIENT_SECRET",
    "RBW_CODE",
    "RBW_ERROR_FORMAT",
    "RBW_NONINTERACTIVE",
    "RBW_PROFILE",
    "RBW_SESSION",
    "RBW_TTY",
    "RBW_UNLOCK",
];

/// How long a call may take: local calls answer in milliseconds, but the
/// first one may start the agent, and calls that reach the server wait for
/// it.
#[derive(Clone, Copy)]
pub enum Wait {
    Local,
    Network,
}

impl Wait {
    fn limit(self) -> Duration {
        match self {
            Self::Local => Duration::from_secs(30),
            Self::Network => Duration::from_secs(120),
        }
    }
}

/// How long a sign-in may take from when it goes on in a browser: the ten
/// minutes rbw gives the person, after which it fails by itself, then what
/// a call to the server may take.
const SSO_LIMIT: Duration = Duration::from_secs(12 * 60);

/// Where the packages put the `rbw` and `rbw-agent` that come with the app,
/// from the folder above the one of its executable: the bundle's
/// `Contents/Helpers` on macOS, `libexec/rbw-desktop` beside `bin`
/// elsewhere. Neither is on `PATH`; the command line tool links the
/// terminal's `rbw` to this one.
pub(super) const BUNDLED: &str = if cfg!(target_os = "macos") {
    "Helpers"
} else {
    "libexec/rbw-desktop"
};

pub struct Rbw {
    path: PathBuf,
    /// Whether it is the one bundled with the app.
    bundled: bool,
    /// What `rbw --version` printed, once asked.
    version: OnceLock<Version>,
}

impl Rbw {
    /// The `rbw` the app runs: the one in `RBW_DESKTOP_RBW`, else the one
    /// bundled with it. Only a build without one, such as one run from
    /// source, runs the one on `PATH`. Each must be recent enough.
    pub fn find() -> Result<Self> {
        if let Some(path) = std::env::var_os(RBW_ENV).filter(|path| !path.is_empty()) {
            return Self::checked(PathBuf::from(path), false);
        }
        if let Some(path) = bundled() {
            return Self::checked(path, true);
        }
        let path = std::env::var_os("PATH")
            .and_then(|path| {
                std::env::split_paths(&path)
                    .map(|dir| dir.join("rbw"))
                    .find(|path| path.is_file())
            })
            .ok_or(Error::RbwNotFound)?;
        Self::checked(path, false)
    }

    fn checked(path: PathBuf, bundled: bool) -> Result<Self> {
        let rbw = Self {
            path,
            bundled,
            version: OnceLock::new(),
        };
        let version = rbw.version()?;
        if version.is_enough() {
            Ok(rbw)
        } else {
            Err(Error::RbwTooOld {
                found: version.text.clone(),
                required: REQUIRED_RBW.to_string(),
            })
        }
    }

    /// An `rbw` that may not be recent enough, or not rbw-ng at all, to ask
    /// its version.
    pub fn at(path: PathBuf) -> Self {
        Self {
            path,
            bundled: false,
            version: OnceLock::new(),
        }
    }

    /// The app's own `rbw`: the bundled one, when the app runs it.
    pub fn own(&self) -> Option<&Path> {
        self.bundled.then_some(self.path.as_path())
    }

    /// Whether `rbw` is somewhere that goes away: in an app on a disk
    /// image, or one that macOS runs from a temporary copy because it was
    /// opened where it was downloaded (App Translocation). A service or a
    /// link set up with it would run nothing once the image is ejected or
    /// the Mac restarts.
    pub fn is_transient(&self) -> bool {
        cfg!(target_os = "macos") && transient(&self.path)
    }

    /// The version `rbw --version` prints, asked once: the program at the
    /// path doesn't change while the app runs it.
    pub fn version(&self) -> Result<&Version> {
        if let Some(version) = self.version.get() {
            return Ok(version);
        }
        let output = self.run(None, &["--version"], None, Wait::Local)?;
        let version = Version::of(&String::from_utf8_lossy(&output));
        Ok(self.version.get_or_init(|| version))
    }

    /// Runs `rbw` for a profile and returns its output, or how it failed.
    pub fn run<S: AsRef<OsStr>>(
        &self,
        profile: Option<&AccountId>,
        args: &[S],
        stdin: Option<&[u8]>,
        wait: Wait,
    ) -> Result<Zeroizing<Vec<u8>>, Failure> {
        self.run_with_env(profile, args, stdin, &[], wait)
    }

    /// Runs `rbw` with more variables in its environment, for secrets that
    /// it reads from there.
    pub fn run_with_env<S: AsRef<OsStr>>(
        &self,
        profile: Option<&AccountId>,
        args: &[S],
        stdin: Option<&[u8]>,
        env: &[(&str, &str)],
        wait: Wait,
    ) -> Result<Zeroizing<Vec<u8>>, Failure> {
        self.run_within(profile, args, stdin, env, wait.limit())
    }

    /// Runs an `rbw` that signs in, which `watch` follows and can end. While
    /// the person signs in in a browser, it has the time rbw gives them.
    pub fn sign_in<S: AsRef<OsStr>>(
        &self,
        profile: &AccountId,
        args: &[S],
        password: &[u8],
        env: &[(&str, &str)],
        watch: &SignInWatch,
    ) -> Result<(), Failure> {
        let limit = Wait::Network.limit();
        self.run_watched(Some(profile), args, Some(password), env, limit, Some(watch))?;
        Ok(())
    }

    /// The command for one call. Every variable that changes how `rbw`
    /// runs is the app's to choose, so none comes from the environment the
    /// app started in: a `RBW_UNLOCK=device` there would make calls wait for
    /// device approval instead of reporting a locked vault, and an
    /// `RBW_CODE` would be sent as a two-step code.
    fn command<S: AsRef<OsStr>>(
        &self,
        profile: Option<&AccountId>,
        args: &[S],
        env: &[(&str, &str)],
    ) -> Command {
        let mut command = Command::new(&self.path);
        for name in RBW_VARIABLES {
            command.env_remove(name);
        }
        command
            .args(args)
            .envs(env.iter().copied())
            .env("RBW_NONINTERACTIVE", "1")
            .env("RBW_ERROR_FORMAT", "json");
        // the default profile is the one without RBW_PROFILE
        if let Some(profile) = profile.filter(|profile| !profile.is_default()) {
            command.env("RBW_PROFILE", profile.profile());
        }
        command
    }

    fn run_within<S: AsRef<OsStr>>(
        &self,
        profile: Option<&AccountId>,
        args: &[S],
        stdin: Option<&[u8]>,
        env: &[(&str, &str)],
        limit: Duration,
    ) -> Result<Zeroizing<Vec<u8>>, Failure> {
        self.run_watched(profile, args, stdin, env, limit, None)
    }

    fn run_watched<S: AsRef<OsStr>>(
        &self,
        profile: Option<&AccountId>,
        args: &[S],
        stdin: Option<&[u8]>,
        env: &[(&str, &str)],
        limit: Duration,
        sign_in: Option<&SignInWatch>,
    ) -> Result<Zeroizing<Vec<u8>>, Failure> {
        let watch = sign_in.cloned().unwrap_or_default();
        let signs_in = sign_in.is_some();
        let mut command = self.command(profile, args, env);
        command
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // from the start: a stalled rbw may not even read its input
        let mut deadline = Instant::now() + limit;
        let started = watch
            .spawn(&mut command, |child| {
                (child.stdin.take(), child.stdout.take(), child.stderr.take())
            })
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::NotFound => Error::RbwNotFound,
                _ => Error::Other(format!("can't run {}: {error}", self.path.display())),
            })?;
        let Some((input_pipe, output_pipe, error_pipe)) = started else {
            return Err(Error::Canceled.into());
        };

        // Threads of their own, not scoped: a program rbw started may keep
        // its pipes open after it ends or is killed, and nothing may wait
        // for them past the deadline. They end once the pipes close.
        let stdout = read_in_thread(output_pipe, |_| {});
        let (send_page, pages) = mpsc::channel();
        let mut find_page = sso_page_finder();
        let stderr = read_in_thread(error_pipe, move |output| {
            if signs_in && let Some(page) = find_page(output) {
                let _ = send_page.send(page);
            }
        });
        if let (Some(input), Some(mut pipe)) = (stdin, input_pipe) {
            let input = Zeroizing::new(input.to_vec());
            // a failed write shows as rbw's own error about its input
            std::thread::spawn(move || pipe.write_all(&input));
        }

        let mut pause = Duration::from_millis(1);
        let status = loop {
            if let Ok(page) = pages.try_recv() {
                deadline = deadline.max(Instant::now() + SSO_LIMIT);
                watch.show(page);
            }
            match watch.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() >= deadline => {
                    watch.stop();
                    return Err(Error::Timeout.into());
                }
                Ok(None) => {
                    std::thread::sleep(pause);
                    pause = (pause * 2).min(Duration::from_millis(20));
                }
                Err(error) => {
                    watch.stop();
                    return Err(Error::Other(format!("can't wait for rbw: {error}")).into());
                }
            }
        };
        // one that finished anyway did sign in
        if !status.success() && watch.is_canceled() {
            return Err(Error::Canceled.into());
        }
        let stdout = collect(&stdout, deadline)?;
        let stderr = collect(&stderr, deadline)?;
        if status.success() {
            Ok(stdout)
        } else {
            Err(failure(&String::from_utf8_lossy(&stderr)))
        }
    }

    /// Runs `rbw` and parses its JSON output.
    pub fn json<T: serde::de::DeserializeOwned, S: AsRef<OsStr>>(
        &self,
        profile: Option<&AccountId>,
        args: &[S],
        stdin: Option<&[u8]>,
        wait: Wait,
    ) -> Result<T> {
        let output = self.run(profile, args, stdin, wait)?;
        serde_json::from_slice(&output)
            .map_err(|error| Error::Other(format!("rbw answered with unexpected JSON: {error}")))
    }
}

/// Reads a pipe to its end in a thread, for [`collect`]. `seen` gets what
/// was read so far each time there is more.
fn read_in_thread(
    pipe: Option<impl Read + Send + 'static>,
    seen: impl FnMut(&[u8]) + Send + 'static,
) -> Receiver<Zeroizing<Vec<u8>>> {
    let (send, receive) = mpsc::sync_channel(1);
    std::thread::spawn(move || send.send(read_all(pipe, seen)));
    receive
}

/// Finds the SSO page in what `rbw login` prints on stderr while it waits
/// for the person: the first line that is a web address and nothing else.
/// Its sentences around it have another, the one the browser comes back to.
/// Call it with all of the output each time there is more. It looks at the
/// start of the output only, where rbw has it.
fn sso_page_finder() -> impl FnMut(&[u8]) -> Option<SsoPage> {
    const START: usize = 64 * 1024;
    let (mut looked, mut done) = (0, false);
    move |output| {
        let output = &output[..output.len().min(START)];
        while !done {
            let length = output[looked..].iter().position(|byte| *byte == b'\n')?;
            let line = &output[looked..looked + length];
            looked += length + 1;
            if let Some(page) = sso_page(line) {
                done = true;
                return Some(page);
            }
        }
        None
    }
}

fn sso_page(line: &[u8]) -> Option<SsoPage> {
    SsoPage::new(std::str::from_utf8(line).ok()?.trim())
}

/// What a pipe's thread read, once the pipe closed; a timeout if it is
/// still open at the deadline.
fn collect(
    output: &Receiver<Zeroizing<Vec<u8>>>,
    deadline: Instant,
) -> Result<Zeroizing<Vec<u8>>, Failure> {
    match output.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(output) => Ok(output),
        Err(RecvTimeoutError::Timeout) => Err(Error::Timeout.into()),
        // the thread panicked: nothing was read
        Err(RecvTimeoutError::Disconnected) => Ok(Zeroizing::default()),
    }
}

/// Room for an item with its secrets, so that the buffer rarely grows.
const OUTPUT_CAPACITY: usize = 64 * 1024;

fn read_all(pipe: Option<impl Read>, mut seen: impl FnMut(&[u8])) -> Zeroizing<Vec<u8>> {
    let mut output = Zeroizing::new(Vec::with_capacity(OUTPUT_CAPACITY));
    let Some(mut pipe) = pipe else {
        return output;
    };
    let mut chunk = Zeroizing::new([0_u8; 8 * 1024]);
    loop {
        let read = match pipe.read(&mut chunk[..]) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        // grown by hand, never by the vector itself, which would leave the
        // old buffer with its secrets in freed memory: this one is zeroed
        // as it drops
        if output.len() + read > output.capacity() {
            let capacity = (output.capacity() * 2).max(output.len() + read);
            let mut grown = Zeroizing::new(Vec::with_capacity(capacity));
            grown.extend_from_slice(&output);
            output = grown;
        }
        output.extend_from_slice(&chunk[..read]);
        seen(&output);
    }
    output
}

/// The `rbw` bundled with this program, if it has one. Resolved: a link to
/// the executable, such as one in a folder on `PATH`, leads to where the
/// app was unpacked.
fn bundled() -> Option<PathBuf> {
    let exe = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .ok()?;
    Some(exe.parent()?.parent()?.join(BUNDLED).join("rbw")).filter(|path| path.is_file())
}

/// Whether `rbw` sits where the packages put the app's: in this app, or in
/// a copy of it somewhere else.
pub fn in_an_app(rbw: &Path) -> bool {
    rbw.ends_with(Path::new(BUNDLED).join("rbw"))
}

fn transient(path: &Path) -> bool {
    path.starts_with("/Volumes")
        || path
            .components()
            .any(|part| part.as_os_str() == "AppTranslocation")
}

/// An `rbw --version`.
#[derive(Clone, Debug)]
pub struct Version {
    /// rbw-ng's version number, or the whole text for another program, such
    /// as the original rbw.
    pub text: String,
    // None for another program than rbw-ng
    numbers: Option<[u64; 3]>,
}

impl Version {
    fn of(output: &str) -> Self {
        let line = output.trim();
        let numbers = line
            .strip_prefix("rbw-ng ")
            .and_then(|version| numbers(version.trim()));
        Self {
            text: match numbers {
                Some(_) => line["rbw-ng ".len()..].trim().to_string(),
                None => line.to_string(),
            },
            numbers,
        }
    }

    fn is_enough(&self) -> bool {
        self.numbers
            .is_some_and(|numbers| Some(numbers) >= self::numbers(REQUIRED_RBW))
    }

    /// Whether this is rbw-ng `release` or a later one.
    pub fn since(&self, release: [u64; 3]) -> bool {
        self.numbers.is_some_and(|numbers| numbers >= release)
    }

    /// rbw-ng's version number; `None` for another program.
    pub fn rbw_ng(&self) -> Option<&str> {
        self.numbers.map(|_| self.text.as_str())
    }

    /// Whether both are the same release of rbw-ng, whose agent protocol
    /// version comes from the release's numbers: their agents are the same
    /// to either.
    pub fn same_release(&self, other: &Self) -> bool {
        self.numbers.is_some() && self.numbers == other.numbers
    }
}

// The major, minor and patch numbers, without a pre-release or build part.
fn numbers(version: &str) -> Option<[u64; 3]> {
    let core = version.split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|part| part.parse().ok());
    let numbers = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some(numbers)
}

/// How a call failed: the error, and rbw's code for it when it gave one.
#[derive(Debug)]
pub struct Failure {
    pub code: Option<String>,
    pub error: Error,
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self { code: None, error }
    }
}

impl From<Failure> for Error {
    fn from(failure: Failure) -> Self {
        failure.error
    }
}

/// An error as rbw's JSON has it: a failed call's, or a status's failed sync.
#[derive(serde::Deserialize)]
pub struct JsonError {
    code: String,
    #[serde(default, deserialize_with = "bounded")]
    message: String,
    #[serde(default)]
    methods: Vec<u8>,
}

/// A message for the log, which may quote the server: its start, on one line.
fn bounded<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    const MAX: usize = 1000;
    let message = <String as serde::Deserialize>::deserialize(deserializer)?;
    Ok(message
        .chars()
        .take(MAX)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect())
}

/// How a call failed, from the JSON line `RBW_ERROR_FORMAT=json` prints.
fn failure(stderr: &str) -> Failure {
    let Some(error) = stderr
        .lines()
        .rev()
        .find_map(|line| serde_json::from_str::<JsonError>(line).ok())
    else {
        // for the log, which an SSO page's address stays out of: it names
        // the sign-in
        let lines: Vec<_> = stderr
            .lines()
            .filter(|line| sso_page(line.as_bytes()).is_none())
            .collect();
        return Error::Other(lines.join("\n").trim().to_string()).into();
    };
    let code = error.code.clone();
    Failure {
        error: error_from(error),
        code: Some(code),
    }
}

pub fn error_from(error: JsonError) -> Error {
    match error.code.as_str() {
        "not_logged_in" => Error::NotSignedIn,
        "locked" | "session_invalid" => Error::Locked,
        "input_required" => Error::PasswordRequired,
        "incorrect_password" => Error::WrongPassword,
        "two_step_required" => Error::TwoStepRequired {
            methods: error
                .methods
                .iter()
                .filter_map(|id| match id {
                    0 => Some(TwoStepMethod::Authenticator),
                    1 => Some(TwoStepMethod::Email),
                    3 => Some(TwoStepMethod::YubiKey),
                    _ => None,
                })
                .collect(),
        },
        "new_device_code_required" => Error::NewDeviceCodeRequired,
        "registration_required" => Error::RegistrationRequired,
        "incorrect_code" => Error::WrongCode,
        "two_step_unsupported" => Error::TwoStepUnsupported,
        "reprompt_required" => Error::RepromptRequired,
        "touch_id_canceled" => Error::TouchIdCanceled,
        "touch_id_unavailable" => Error::TouchIdUnavailable,
        "not_found" => Error::NotFound,
        "conflict" => Error::Conflict,
        // rbw has no revision date for the item until it syncs, as with a
        // local copy from before rbw-ng 1.19: a sync fixes it, as for a
        // conflict
        "missing_revision" => Error::Conflict,
        // rbw read a value from its local copy that the agent no longer
        // knows, as when a sync changes the item during the command (rbw-ng
        // after 1.20): a sync fixes it, as for a conflict
        "stale_value" => Error::Conflict,
        "local_state" if attachments_at_risk(&error.message) => Error::AttachmentsAtRisk,
        "local_state" => Error::SavedNotSynced,
        "forbidden" => Error::ReadOnly,
        "invalid_input" => Error::InvalidItem(error.message),
        "network" => Error::Offline,
        "wrong_server" => Error::WrongServer,
        "server" => Error::Server {
            reason: refusal_reason(&error.message),
            message: error.message,
        },
        _ => Error::Other(error.message),
    }
}

/// Whether an edit left attachments that may no longer open. rbw-ng 1.23
/// has no code of its own for it, so its message is the one thing that
/// tells it from an ordinary `local_state`, which any other wording stays.
fn attachments_at_risk(message: &str) -> bool {
    [
        "the entry was saved, but attachments that were added elsewhere at the same moment \
         can't be opened anymore (",
        "attachments were added elsewhere while the entry was edited (",
    ]
    .iter()
    .any(|start| {
        message
            .strip_prefix("rbw item edit: ")
            .is_some_and(|message| message.starts_with(start))
    })
}

/// The server's own words in the message of a request it refused, which
/// rbw-ng 1.23 and later end with them: `rbw item create: api request
/// returned error: 400: The field Notes…`. `None` without any, and for the
/// messages of other shapes, which are rbw's.
fn refusal_reason(message: &str) -> Option<String> {
    let (_, answer) = message.split_once("api request returned error: ")?;
    let (status, reason) = answer.split_once(": ")?;
    let reason = reason.trim();
    let is_status = status.len() == 3 && status.bytes().all(|b| b.is_ascii_digit());
    (is_status && !reason.is_empty()).then(|| reason.to_string())
}

pub fn method_id(method: TwoStepMethod) -> u8 {
    match method {
        TwoStepMethod::Authenticator => 0,
        TwoStepMethod::Email => 1,
        TwoStepMethod::YubiKey => 3,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error_from(stderr: &str) -> Error {
        failure(stderr).error
    }

    #[test]
    fn errors_come_from_their_code() {
        assert_eq!(
            error_from(r#"{"code":"locked","message":"rbw item list: the vault is locked"}"#),
            Error::Locked
        );
        assert_eq!(
            error_from(
                "warning first\n{\"code\":\"two_step_required\",\"methods\":[0,1,2],\"message\":\"x\"}\n"
            ),
            Error::TwoStepRequired {
                methods: vec![TwoStepMethod::Authenticator, TwoStepMethod::Email]
            }
        );
        assert_eq!(
            error_from(r#"{"code":"server","status":500,"message":"rbw sync: 500"}"#),
            Error::Server {
                message: "rbw sync: 500".into(),
                reason: None
            }
        );
        assert_eq!(
            error_from(r#"{"code":"registration_required","message":"m"}"#),
            Error::RegistrationRequired
        );
        assert_eq!(
            error_from(r#"{"code":"reprompt_required","message":"m"}"#),
            Error::RepromptRequired
        );
        assert_eq!(
            error_from(r#"{"code":"wrong_server","message":"m"}"#),
            Error::WrongServer
        );
        assert_eq!(
            error_from(r#"{"code":"local_state","message":"m"}"#),
            Error::SavedNotSynced
        );
        assert_eq!(
            error_from(r#"{"code":"missing_revision","message":"m"}"#),
            Error::Conflict
        );
        assert_eq!(
            error_from(r#"{"code":"stale_value","message":"m"}"#),
            Error::Conflict
        );
        assert_eq!(
            error_from(r#"{"code":"something_new","message":"m"}"#),
            Error::Other("m".into())
        );
        assert_eq!(
            error_from("error: unexpected argument\n"),
            Error::Other("error: unexpected argument".into())
        );
    }

    #[test]
    fn attachments_at_risk_are_told_from_an_unfinished_save() {
        let error = |message: &str| {
            let json = serde_json::json!({ "code": "local_state", "message": message });
            error_from(&json.to_string())
        };
        // as rbw-ng 1.23.0 says them, with why at the end
        for message in [
            "rbw item edit: the entry was saved, but attachments that were added elsewhere at \
             the same moment can't be opened anymore (\"a1\", \"b2\"): attach their files \
             again, and remove these: api request returned error: 500",
            "rbw item edit: attachments were added elsewhere while the entry was edited \
             (\"a1\"), and rbw can't tell whether the edit was kept, nor whether they can \
             still be opened: run `rbw sync`, look at the entry and try to download them before \
             you remove anything: error making api request",
        ] {
            assert_eq!(error(message), Error::AttachmentsAtRisk, "{message}");
        }
        // anything else is what it was
        for message in [
            "rbw item edit: the server accepted the change, but reading its response failed; \
             run `rbw sync` and do not retry the change: error making api request",
            "rbw item create: the server accepted the change, but reading its response failed",
            "rbw item edit: something about attachments",
            "",
        ] {
            assert_eq!(error(message), Error::SavedNotSynced, "{message}");
        }
    }

    #[test]
    fn a_refusal_gives_the_servers_reason_only() {
        let reason = |message: &str| {
            let json = serde_json::json!({ "code": "server", "message": message });
            match error_from(&json.to_string()) {
                // the log has it all
                Error::Server {
                    message: whole,
                    reason,
                } if whole == message => reason,
                error => panic!("{error:?}"),
            }
        };
        assert_eq!(
            reason(
                "rbw item create: api request returned error: 400: The field Notes exceeds \
                 the maximum encrypted value length of 10000 characters."
            )
            .as_deref(),
            Some("The field Notes exceeds the maximum encrypted value length of 10000 characters.")
        );
        // with what rbw was doing, and a reason with a colon of its own
        assert_eq!(
            reason(
                "rbw sync: failed to sync database from server: api request returned error: \
                 429: Trop de demandes: réessayez plus tard"
            )
            .as_deref(),
            Some("Trop de demandes: réessayez plus tard")
        );
        for without in [
            "rbw item create: api request returned error: 502",
            "rbw item create: api request returned error: 400: ",
            "rbw item create: api request returned error: nothing: known",
            "rbw item create: error making api request: connection closed",
            "rbw item list: the server's answer is larger than 512 MiB, the most that rbw reads",
            "rbw login: device approval is rate limited; try again later",
            "",
        ] {
            assert_eq!(reason(without), None, "{without}");
        }
    }

    #[test]
    fn versions_count_for_rbw_ng_only() {
        let enough = |output: &str| Version::of(output).is_enough();
        assert!(enough("rbw-ng 1.19.0\n"));
        assert!(enough("rbw-ng 1.20.3"));
        assert!(enough("rbw-ng 2.0.0-dev"));
        assert!(!enough("rbw-ng 1.18.1\n"));
        assert!(!enough("rbw 1.19.0"));
        assert!(!enough("rbw 1.13.2"));
        assert!(!enough("rbw-ng 1.19"));
        assert!(!enough(""));
        assert_eq!(Version::of("rbw-ng 1.18.1\n").text, "1.18.1");
        assert_eq!(Version::of("rbw 1.13.2\n").text, "rbw 1.13.2");
    }

    #[test]
    fn the_same_release_shares_its_agent() {
        let same = |a: &str, b: &str| Version::of(a).same_release(&Version::of(b));
        assert!(same("rbw-ng 1.19.0", "rbw-ng 1.19.0\n"));
        assert!(same("rbw-ng 1.19.0-dev", "rbw-ng 1.19.0"));
        assert!(!same("rbw-ng 1.18.1", "rbw-ng 1.19.0"));
        assert!(!same("rbw 1.13.2", "rbw 1.13.2"));
        assert_eq!(Version::of("rbw-ng 1.18.1").rbw_ng(), Some("1.18.1"));
        assert_eq!(Version::of("rbw 1.13.2").rbw_ng(), None);
    }

    #[test]
    fn a_bundled_rbw_is_in_an_app() {
        let app = if cfg!(target_os = "macos") {
            "/Applications/Fastwarden.app/Contents/Helpers/rbw"
        } else {
            "/usr/libexec/rbw-desktop/rbw"
        };
        assert!(in_an_app(Path::new(app)));
        assert!(!in_an_app(Path::new("/opt/homebrew/bin/rbw")));
        assert!(!in_an_app(Path::new("/usr/bin/rbw")));
    }

    #[test]
    fn an_app_on_a_disk_image_or_translocated_is_transient() {
        let app = "Fastwarden.app/Contents/Helpers/rbw";
        assert!(transient(&PathBuf::from("/Volumes/Fastwarden").join(app)));
        assert!(transient(
            &PathBuf::from("/private/var/folders/x/T/AppTranslocation/1A2B/d").join(app)
        ));
        assert!(!transient(&PathBuf::from("/Applications").join(app)));
        assert!(!transient(&PathBuf::from("/opt/homebrew/bin/rbw")));
    }

    #[test]
    fn runs_with_a_timeout_and_reports_a_missing_rbw() {
        let rbw = Rbw::at(PathBuf::from("/nonexistent/rbw"));
        assert_eq!(
            rbw.run(None, &["status"], None, Wait::Local)
                .unwrap_err()
                .error,
            Error::RbwNotFound
        );
        assert_eq!(
            failure(r#"{"code":"two_step_code_sent","message":"m"}"#)
                .code
                .as_deref(),
            Some("two_step_code_sent")
        );
        let sleep = Rbw::at(PathBuf::from("/bin/sleep"));
        let start = Instant::now();
        let output = sleep.run(None, &["0.05"], None, Wait::Local).unwrap();
        assert!(output.is_empty());
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn reads_more_than_its_first_buffer() {
        let input: Vec<u8> = (0..OUTPUT_CAPACITY * 3 + 17).map(|i| i as u8).collect();
        let output = read_all(Some(std::io::Cursor::new(input.clone())), |_| {});
        assert_eq!(*output, input);
        assert!(read_all(None::<std::io::Empty>, |_| {}).is_empty());
    }

    #[test]
    fn rbw_gets_only_the_variables_the_app_chooses() {
        let rbw = Rbw::at(PathBuf::from("/bin/true"));
        let variables = |command: &Command| -> Vec<(String, Option<String>)> {
            let mut variables: Vec<_> = command
                .get_envs()
                .map(|(name, value)| {
                    (
                        name.to_string_lossy().into_owned(),
                        value.map(|value| value.to_string_lossy().into_owned()),
                    )
                })
                .filter(|(name, _)| name.starts_with("RBW_"))
                .collect();
            variables.sort();
            variables
        };
        let cleared = |set: &[(&str, &str)]| -> Vec<(String, Option<String>)> {
            let mut expected: Vec<_> = RBW_VARIABLES
                .iter()
                .map(|name| {
                    let value = set
                        .iter()
                        .find(|(set, _)| set == name)
                        .map(|(_, value)| (*value).to_string());
                    ((*name).to_string(), value)
                })
                .collect();
            expected.sort();
            expected
        };

        // a call for the default profile sets only what every call needs
        let command = rbw.command(None, &["list"], &[]);
        assert_eq!(
            variables(&command),
            cleared(&[("RBW_ERROR_FORMAT", "json"), ("RBW_NONINTERACTIVE", "1")])
        );

        // what a call passes goes through, and so does its profile
        let profile = AccountId::new("work".to_string());
        let command = rbw.command(Some(&profile), &["login"], &[("RBW_CODE", "123456")]);
        assert_eq!(
            variables(&command),
            cleared(&[
                ("RBW_CODE", "123456"),
                ("RBW_ERROR_FORMAT", "json"),
                ("RBW_NONINTERACTIVE", "1"),
                ("RBW_PROFILE", profile.profile()),
            ])
        );
    }

    #[test]
    fn asks_the_version_once() {
        let rbw = Rbw::at(PathBuf::from("/bin/echo"));
        let first: *const Version = rbw.version().unwrap();
        let second: *const Version = rbw.version().unwrap();
        assert_eq!(first, second);
        assert_eq!(rbw.version().unwrap().rbw_ng(), None);
    }

    #[test]
    fn a_program_left_with_its_pipes_doesnt_hold_up_a_timeout() {
        // the shell ends at the deadline, its child keeps stdout and stderr
        let shell = Rbw::at(PathBuf::from("/bin/sh"));
        let start = Instant::now();
        let failure = shell
            .run_within(
                None,
                &["-c", "sleep 3 & sleep 3"],
                None,
                &[],
                Duration::from_millis(200),
            )
            .unwrap_err();
        assert_eq!(failure.error, Error::Timeout);
        assert!(start.elapsed() < Duration::from_secs(2));

        // the shell ends at once, its child keeps them past the deadline
        let start = Instant::now();
        let failure = shell
            .run_within(
                None,
                &["-c", "sleep 3 &"],
                None,
                &[],
                Duration::from_millis(200),
            )
            .unwrap_err();
        assert_eq!(failure.error, Error::Timeout);
        assert!(start.elapsed() < Duration::from_secs(2));

        // and one that closes them answers as usual
        let output = shell
            .run_within(
                None,
                &["-c", "echo hi; sleep 3 >/dev/null 2>&1 &"],
                None,
                &[],
                Duration::from_secs(5),
            )
            .unwrap();
        assert_eq!(&output[..], b"hi\n");
    }

    #[test]
    fn times_out_while_rbw_doesnt_read_its_input() {
        // more than a pipe holds, to a program that never reads it
        let input = vec![b'x'; 1024 * 1024];
        let sleep = Rbw::at(PathBuf::from("/bin/sleep"));
        let start = Instant::now();
        let failure = sleep
            .run_within(None, &["10"], Some(&input), &[], Duration::from_millis(200))
            .unwrap_err();
        assert_eq!(failure.error, Error::Timeout);
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    /// What `rbw login --password-stdin` prints for an SSO account, before
    /// its result.
    const SSO_NOTICE: &str = "\
Log in with SSO in the browser that opens. If none opens, or it opens on another computer, open this address:
  https://vault.example.com/#/sso?clientId=cli&redirectUri=http%3A%2F%2Flocalhost%3A8065&state=s3cret&identifier=acme
The browser has to reach http://localhost:8065 on this computer to finish (over SSH, forward the port with ssh -L 8065:localhost:8065).
Waiting up to 10 minutes (Ctrl-C to cancel)…
";

    #[test]
    fn finds_the_sso_page_as_the_output_comes() {
        let page = "https://vault.example.com/#/sso?clientId=cli\
                    &redirectUri=http%3A%2F%2Flocalhost%3A8065&state=s3cret&identifier=acme";
        // whole, or a byte at a time: once, when its line is complete
        for step in [SSO_NOTICE.len(), 1] {
            let mut find = sso_page_finder();
            let found: Vec<_> = (1..=SSO_NOTICE.len() / step)
                .filter_map(|n| find(&SSO_NOTICE.as_bytes()[..n * step]))
                .collect();
            assert_eq!(found, [SsoPage::new(page).unwrap()], "{step}");
        }
        for without in [
            "",
            "https://vault.example.com/no-line-break",
            "The browser has to reach http://localhost:8065 on this computer\n",
            "  file:///etc/passwd\n  javascript://alert(1)\n",
            "{\"code\":\"locked\",\"message\":\"https://vault.example.com\"}\n",
        ] {
            assert_eq!(sso_page_finder()(without.as_bytes()), None, "{without}");
        }
        let late = format!("{}\n  https://vault.example.com\n", "x".repeat(64 * 1024));
        assert_eq!(sso_page_finder()(late.as_bytes()), None);
    }

    #[test]
    fn an_sso_page_stays_out_of_errors() {
        assert_eq!(
            error_from(&format!(
                "{SSO_NOTICE}{}",
                r#"{"code":"other","message":"rbw login: the SSO login didn't finish"}"#
            )),
            Error::Other("rbw login: the SSO login didn't finish".into())
        );
        // without a result, as when something else ended rbw
        let Error::Other(message) = error_from(SSO_NOTICE) else {
            panic!("an error of its own");
        };
        assert!(
            message.starts_with("Log in with SSO") && !message.contains("s3cret"),
            "{message}"
        );
    }

    #[test]
    fn a_message_is_bounded_and_on_one_line() {
        let long = "x\\n".repeat(4000);
        let Error::Other(message) =
            error_from(&format!(r#"{{"code":"other","message":"{long}"}}"#))
        else {
            panic!("an error of its own");
        };
        assert_eq!(message.chars().count(), 1000);
        assert!(!message.contains('\n'));
    }

    /// Runs `script` as an `rbw` that signs in; the pages it showed are sent.
    fn signs_in(
        script: &'static str,
    ) -> (
        SignInWatch,
        Receiver<SsoPage>,
        std::thread::JoinHandle<Result<(), Failure>>,
    ) {
        let (send, pages) = mpsc::channel();
        let watch = SignInWatch::new(move |page| {
            let _ = send.send(page);
        });
        let watched = watch.clone();
        let signing_in = std::thread::spawn(move || {
            let account = AccountId::default();
            Rbw::at(PathBuf::from("/bin/sh")).sign_in(
                &account,
                &["-c", script],
                b"password",
                &[],
                &watched,
            )
        });
        (watch, pages, signing_in)
    }

    /// Whether the process runs, a zombie nobody waited for included.
    fn runs(pid: &str) -> bool {
        Command::new("/bin/kill")
            .args(["-0", pid])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    }

    #[test]
    fn canceling_ends_the_sign_in_and_nothing_else() {
        // the shell stands in for rbw, and its child for the agent that rbw
        // starts, which keeps the pipes open: their numbers come as the page
        let (watch, pages, signing_in) =
            signs_in("sleep 30 & echo \"https://sso.example/$$/$!\" >&2; wait");
        let page = pages.recv_timeout(Duration::from_secs(10)).unwrap();
        let mut pids = page.address().rsplit('/');
        let (agent, rbw) = (pids.next().unwrap(), pids.next().unwrap());
        assert!(runs(rbw) && runs(agent));

        let start = Instant::now();
        watch.cancel();
        let failure = signing_in.join().unwrap().unwrap_err();
        assert_eq!(failure.error, Error::Canceled);
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(!runs(rbw), "rbw was ended and waited for");
        assert!(runs(agent), "what rbw started was left alone");
        // again, once it is over, does nothing
        watch.cancel();
        assert!(runs(agent));
        Command::new("/bin/kill").arg(agent).status().unwrap();
    }

    #[test]
    fn a_sign_in_that_finished_isnt_canceled() {
        let (watch, pages, signing_in) = signs_in("echo https://sso.example >&2; cat >/dev/null");
        assert!(signing_in.join().unwrap().is_ok());
        assert_eq!(
            pages.recv().unwrap(),
            SsoPage::new("https://sso.example").unwrap()
        );
        watch.cancel();
    }

    #[test]
    fn the_person_has_longer_than_a_call_to_the_server() {
        let run = |script: &str| {
            let watch = SignInWatch::default();
            Rbw::at(PathBuf::from("/bin/sh")).run_watched(
                None,
                &["-c", script],
                None,
                &[],
                Duration::from_millis(300),
                Some(&watch),
            )
        };
        assert_eq!(run("sleep 1").unwrap_err().error, Error::Timeout);
        run("echo https://sso.example >&2; sleep 1").unwrap();
    }
}
