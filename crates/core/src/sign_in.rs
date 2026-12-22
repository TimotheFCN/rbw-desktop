//! Following a sign-in from another thread while it waits for the person,
//! as an organization's single sign-on (SSO) does in a browser, and ending
//! it.

use std::io;
use std::process::{Child, Command, ExitStatus};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// The page of an organization's single sign-on, which finishes a sign-in
/// in a browser on this computer.
#[derive(Clone, PartialEq, Eq)]
pub struct SsoPage(String);

impl SsoPage {
    /// Longer than any real one: more is something else, not worth showing.
    const MAX: usize = 4096;

    /// The page at `address`: a web address, http or https and nothing
    /// else a system would open, in plain characters that show as they are.
    /// One with a name or password in it isn't shown: it would show them,
    /// and can pass for another server's (`https://bank.example@other`).
    pub fn new(address: &str) -> Option<Self> {
        let (scheme, rest) = address.split_once("://")?;
        let web = scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http");
        let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
        (web && !host.is_empty()
            && !host.contains('@')
            && address.len() <= Self::MAX
            && address.bytes().all(|byte| byte.is_ascii_graphic()))
        .then(|| Self(address.to_string()))
    }

    pub fn address(&self) -> &str {
        &self.0
    }
}

/// Without the address, whose query names the sign-in, as a log may show it.
impl std::fmt::Debug for SsoPage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SsoPage([redacted])")
    }
}

/// A sign-in under way: it says when the sign-in goes on in a browser, and
/// ends it. Clones follow the same one; a new sign-in takes a new watch.
#[derive(Clone)]
pub struct SignInWatch {
    run: Arc<Mutex<Run>>,
    on_page: Arc<dyn Fn(SsoPage) + Send + Sync>,
}

#[derive(Default)]
struct Run {
    canceled: bool,
    /// The process that signs in, from its start until it was waited for.
    /// Only this handle ends it, so nothing else ever is: not the agent it
    /// may have started, nor a later process that got its number.
    process: Option<Child>,
}

impl Default for SignInWatch {
    fn default() -> Self {
        Self::new(|_| {})
    }
}

impl SignInWatch {
    /// `on_page` hears, on the thread that signs in, of the page where the
    /// person goes on. The system opens it too: it is for when no browser
    /// came up.
    pub fn new(on_page: impl Fn(SsoPage) + Send + Sync + 'static) -> Self {
        Self {
            run: Arc::default(),
            on_page: Arc::new(on_page),
        }
    }

    /// Ends the sign-in, which then fails with
    /// [`Error::Canceled`](crate::Error::Canceled), and any that starts with
    /// this watch later. It doesn't wait, and does nothing once the sign-in
    /// is over.
    pub fn cancel(&self) {
        let mut run = self.run();
        run.canceled = true;
        if let Some(process) = &mut run.process {
            // it may have ended by itself
            let _ = process.kill();
        }
    }

    pub(crate) fn is_canceled(&self) -> bool {
        self.run().canceled
    }

    pub(crate) fn show(&self, page: SsoPage) {
        (self.on_page)(page);
    }

    /// Starts the sign-in's process and gives `pipes` its pipes; `None` if
    /// the sign-in was canceled before.
    pub(crate) fn spawn<T>(
        &self,
        command: &mut Command,
        pipes: impl FnOnce(&mut Child) -> T,
    ) -> io::Result<Option<T>> {
        let mut run = self.run();
        if run.canceled {
            return Ok(None);
        }
        let pipes = pipes(run.process.insert(command.spawn()?));
        Ok(Some(pipes))
    }

    /// How the process ended, once it has.
    pub(crate) fn try_wait(&self) -> io::Result<Option<ExitStatus>> {
        let mut run = self.run();
        let Some(process) = &mut run.process else {
            return Err(io::Error::other("no process runs"));
        };
        let status = process.try_wait()?;
        if status.is_some() {
            run.process = None;
        }
        Ok(status)
    }

    /// Ends the process, without canceling, and waits for it.
    pub(crate) fn stop(&self) {
        if let Some(mut process) = self.run().process.take() {
            let _ = process.kill();
            let _ = process.wait();
        }
    }

    fn run(&self) -> MutexGuard<'_, Run> {
        self.run.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_web_address_is_an_sso_page() {
        for address in [
            "https://vault.example.com/#/sso?clientId=cli&state=abc",
            "http://10.0.0.2:8080/#/sso",
            "HTTPS://vault.example.com",
            "https://vault.example.com/#/sso?identifier=a@b",
        ] {
            assert_eq!(SsoPage::new(address).unwrap().address(), address);
        }
        let long = format!("https://vault.example.com/{}", "a".repeat(SsoPage::MAX));
        for other in [
            "",
            "https://",
            "https:///path",
            "vault.example.com",
            "file:///etc/passwd",
            "javascript://alert(1)",
            "x-apple.systempreferences://a",
            "https://sam:hunter2@vault.example.com/#/sso",
            "https://bank.example@vault.example.com",
            "https://vault.example.com/ and more",
            "https://vault.example.com/\u{1b}[31m",
            // reads as another address than it is
            "https://vault.example.com/\u{202e}moc",
            &long,
        ] {
            assert_eq!(SsoPage::new(other), None, "{other}");
        }
    }

    #[test]
    fn an_sso_page_stays_out_of_logs() {
        let page = SsoPage::new("https://vault.example.com/#/sso?state=s3cret").unwrap();
        assert!(!format!("{page:?}").contains("s3cret"));
    }

    #[test]
    fn nothing_starts_once_canceled() {
        let watch = SignInWatch::default();
        watch.cancel();
        let started = watch.spawn(&mut Command::new("/bin/true"), |_| ()).unwrap();
        assert!(started.is_none() && watch.is_canceled());
    }
}
