//! Signing in: adding an account (its server and email, then the master
//! password, then a code if the server asks for one), or signing in again
//! to an account that is signed out. Every step goes back, and an account
//! added for a sign-in that is then abandoned is removed again.

use futures::StreamExt as _;
use gpui::base::input::{InputEvent, InputState};
use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable as _,
    InteractiveElement as _, IntoElement, KeyBinding, ParentElement as _, Render, SharedString,
    Styled as _, Task, Window, actions, div, point, prelude::FluentBuilder as _, px,
};
use rbw_desktop_core::{
    Account, AccountId, Error, LockState, LoginCode, Secret, Server, SignInWatch, SsoPage,
    TwoStepMethod,
};
use rbw_desktop_ui::{
    ActiveTheme as _, ButtonStyle, IconName, Opening, app_icon, button, card, chrome, field_error,
    field_row, icon, motion, screen_title, segmented_control, text_field,
};

use crate::accounts::{self, AccountMenu, Accounts, Request};
use crate::backend;
use crate::clipboard;
use crate::copied::CopiedSlot;

actions!(sign_in, [Back]);

const CONTEXT: &str = "SignIn";

pub fn init(cx: &mut App) {
    cx.bind_keys([KeyBinding::new("escape", Back, Some(CONTEXT))]);
}

const SERVERS: [&str; 3] = ["bitwarden.com", "bitwarden.eu", "Self-hosted"];
/// The choice of [`SERVERS`] that asks for the server's address.
const SELF_HOSTED: usize = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Step {
    /// The server and the email.
    Account,
    Password,
    /// A two-step login code, by one of the methods the account offers.
    Verification(Vec<TwoStepMethod>),
    /// The code the server emailed to verify this computer.
    NewDevice,
    /// The account's personal API key, which some servers ask for before
    /// they take the master password.
    ApiKey,
}

pub struct SignIn {
    /// The signed-out account signed in to, or `None` while adding one.
    existing: Option<Account>,
    accounts: Vec<Account>,
    /// Whether this is the first account on the computer.
    first: bool,
    step: Step,
    /// Names the step shown, so that each new one plays its entrance.
    generation: usize,
    /// Whether the last move was back, which slides the step in from the
    /// other side.
    went_back: bool,
    server: usize,
    server_url: Entity<InputState>,
    email: Entity<InputState>,
    password: Entity<InputState>,
    code: Entity<InputState>,
    api_key_id: Entity<InputState>,
    api_key_secret: Entity<InputState>,
    method: usize,
    email_sent: bool,
    /// The account made for this sign-in, removed again if it is abandoned.
    added: Option<AccountId>,
    /// An account made for an abandoned sign-in, and what ends once it is
    /// removed, which a new one for the same email waits for.
    removed: Option<(AccountId, futures::channel::oneshot::Receiver<()>)>,
    problem: Option<SharedString>,
    /// Counts wrong entries, each of which shakes the field.
    wrong: usize,
    busy: bool,
    /// The sign-in under way, to end it.
    watch: SignInWatch,
    /// The page the sign-in goes on at in a browser, which shows in place
    /// of the step while it waits for the person.
    browser: Option<SsoPage>,
    browser_focus: FocusHandle,
    browser_task: Task<()>,
    address_copied: CopiedSlot<()>,
    menu_open: bool,
    menu_focus: FocusHandle,
    task: Task<()>,
}

impl EventEmitter<Request> for SignIn {}

impl SignIn {
    /// Adds an account: the first on this computer when `accounts` is empty.
    pub fn add(accounts: Vec<Account>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let this = Self::new(None, accounts, window, cx);
        this.focus_step(window, cx);
        // An account added and then abandoned is removed, even when the
        // window closes or the app quits in the middle.
        cx.on_release(|this, cx| {
            if let Some(id) = this.added.take() {
                backend::forget(cx, move |backend| backend.remove_account(&id));
            }
        })
        .detach();
        cx.on_app_quit(|this, cx| {
            if let Some(id) = this.added.take() {
                backend::block(cx, move |backend| backend.remove_account(&id));
            }
            async {}
        })
        .detach();
        this
    }

    /// Signs in to an account that exists but is signed out.
    pub fn existing(
        account: Account,
        accounts: Vec<Account>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self::new(Some(account), accounts, window, cx);
        this.step = Step::Password;
        this.focus_step(window, cx);
        this
    }

    fn new(
        existing: Option<Account>,
        accounts: Vec<Account>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // A sign-in that nobody waits for any more ends with its screen,
        // before the account made for it goes: in a browser, it would hold
        // on for minutes.
        cx.on_release(|this, cx| this.end_sign_in(cx)).detach();
        cx.on_app_quit(|this, cx| {
            this.end_sign_in(cx);
            async {}
        })
        .detach();
        let mut input = |placeholder: &'static str, masked: bool| {
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .masked(masked)
            });
            cx.subscribe_in(&input, window, Self::on_input).detach();
            input
        };
        Self {
            first: accounts.is_empty(),
            existing,
            accounts,
            step: Step::Account,
            generation: 0,
            went_back: false,
            server: 0,
            server_url: input("https://vault.example.com", false),
            email: input("Email address", false),
            password: input("Master password", true),
            code: input("Verification code", false),
            api_key_id: input("Client ID", false),
            api_key_secret: input("Client secret", true),
            method: 0,
            email_sent: false,
            added: None,
            removed: None,
            problem: None,
            wrong: 0,
            busy: false,
            watch: SignInWatch::default(),
            browser: None,
            browser_focus: cx.focus_handle(),
            browser_task: Task::ready(()),
            address_copied: CopiedSlot::new(),
            menu_open: false,
            menu_focus: cx.focus_handle(),
            task: Task::ready(()),
        }
    }

    /// The account signed in to, once there is one.
    pub fn account(&self) -> Option<&AccountId> {
        self.existing.as_ref().map(|account| &account.id)
    }

    /// Whether the account is signed out because the server ended its
    /// login, rather than for never having had one here.
    fn login_ended(&self) -> bool {
        let id = self.account();
        self.accounts.iter().any(|account| {
            Some(&account.id) == id
                && account.state == LockState::SignedOut
                && account.sync_error == Some(Error::NotSignedIn)
        })
    }

    pub fn set_accounts(&mut self, accounts: Vec<Account>, cx: &mut Context<Self>) {
        if accounts != self.accounts {
            self.accounts = accounts;
            cx.notify();
        }
    }

    fn on_input(
        &mut self,
        _: &Entity<InputState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::PressEnter { .. } => self.next(window, cx),
            InputEvent::Change => {
                if self.problem.take().is_some() {
                    cx.notify();
                }
            }
            InputEvent::Focus | InputEvent::Blur => {}
        }
    }

    fn text(&self, input: &Entity<InputState>, cx: &App) -> String {
        input.read(cx).value().trim().to_string()
    }

    fn email(&self, cx: &App) -> String {
        match &self.existing {
            Some(account) => accounts::name(account),
            None => self.text(&self.email, cx),
        }
    }

    fn chosen_server(&self, cx: &App) -> Option<Server> {
        server(self.server, &self.text(&self.server_url, cx))
    }

    fn go(&mut self, step: Step, back: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.step = step;
        self.went_back = back;
        self.generation += 1;
        self.problem = None;
        self.busy = false;
        self.browser = None;
        self.focus_step(window, cx);
        cx.notify();
    }

    /// A watch for a new sign-in, which shows the page it goes on at.
    fn watch_sign_in(&mut self, window: &mut Window, cx: &mut Context<Self>) -> SignInWatch {
        let (send, mut pages) = futures::channel::mpsc::unbounded();
        self.watch = SignInWatch::new(move |page| {
            // the screen may have gone meanwhile
            let _ = send.unbounded_send(page);
        });
        self.browser_task = cx.spawn_in(window, async move |this, cx| {
            while let Some(page) = pages.next().await {
                this.update_in(cx, |this, window, cx| this.show_browser(page, window, cx))
                    .ok();
            }
        });
        self.watch.clone()
    }

    fn show_browser(&mut self, page: SsoPage, window: &mut Window, cx: &mut Context<Self>) {
        self.browser = Some(page);
        self.address_copied.clear();
        self.went_back = false;
        self.generation += 1;
        window.focus(&self.browser_focus, cx);
        cx.notify();
    }

    /// Ends the sign-in waiting in the browser, for the step it came from.
    fn cancel_browser(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.watch.cancel();
        self.task = Task::ready(());
        self.browser_task = Task::ready(());
        self.go(self.step.clone(), true, window, cx);
    }

    /// Ends the sign-in under way as its screen goes, unless the account is
    /// signed in already, which may be why it goes: rbw is about to finish.
    fn end_sign_in(&self, cx: &App) {
        let signed_in = self.account().is_some_and(|id| {
            Accounts::global(cx)
                .read(cx)
                .get(id)
                .is_some_and(|account| account.state != LockState::SignedOut)
        });
        if !signed_in {
            self.watch.cancel();
        }
    }

    fn focus_step(&self, window: &mut Window, cx: &mut Context<Self>) {
        let input = match self.step {
            Step::Account => &self.email,
            Step::Password => &self.password,
            Step::Verification(_) | Step::NewDevice => &self.code,
            Step::ApiKey => &self.api_key_id,
        };
        input.update(cx, |input, cx| input.focus(window, cx));
    }

    fn back(&mut self, _: &Back, window: &mut Window, cx: &mut Context<Self>) {
        if self.browser.is_some() {
            self.cancel_browser(window, cx);
            return;
        }
        if self.busy {
            return;
        }
        match self.step {
            Step::Account if !self.first => cx.emit(Request::CancelAdd),
            Step::Account => {}
            Step::Password if self.existing.is_none() => {
                // The email or the server may change, so the account made
                // for them goes, and the password typed for it.
                self.abandon_added(cx);
                self.password
                    .update(cx, |password, cx| password.set_value("", window, cx));
                self.go(Step::Account, true, window, cx);
            }
            Step::Password => {}
            Step::Verification(_) | Step::NewDevice | Step::ApiKey => {
                self.code
                    .update(cx, |code, cx| code.set_value("", window, cx));
                self.api_key_secret
                    .update(cx, |secret, cx| secret.set_value("", window, cx));
                self.email_sent = false;
                self.go(Step::Password, true, window, cx);
            }
        }
    }

    fn can_go_back(&self) -> bool {
        match self.step {
            Step::Account => !self.first,
            Step::Password => self.existing.is_none(),
            Step::Verification(_) | Step::NewDevice | Step::ApiKey => true,
        }
    }

    fn next(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        match self.step.clone() {
            Step::Account => self.check_account(window, cx),
            Step::Password => self.sign_in(None, None, window, cx),
            Step::Verification(methods) => {
                let code = self.text(&self.code, cx);
                let method = methods.get(self.method).or(methods.last()).copied();
                if let Some(method) = method
                    && !code.is_empty()
                {
                    let code = LoginCode::TwoStep { method, code };
                    self.sign_in(Some(code), None, window, cx);
                }
            }
            Step::NewDevice => {
                let code = self.text(&self.code, cx);
                if !code.is_empty() {
                    self.sign_in(Some(LoginCode::NewDevice(code)), None, window, cx);
                }
            }
            Step::ApiKey => {
                let id = self.text(&self.api_key_id, cx);
                let secret = Secret::new(self.text(&self.api_key_secret, cx));
                if !id.is_empty() && !secret.is_empty() {
                    self.sign_in(None, Some((id, secret)), window, cx);
                }
            }
        }
    }

    /// Removes the account made for a sign-in that went back to the
    /// server and the email; a new one waits for it to be gone.
    fn abandon_added(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.added.take() else {
            return;
        };
        let (done, removed) = futures::channel::oneshot::channel();
        self.removed = Some((id.clone(), removed));
        backend::forget(cx, move |backend| {
            let result = backend.remove_account(&id);
            done.send(()).ok();
            result
        });
    }

    /// The signed-out account on this computer that has the server and email
    /// entered, but for one on its way out.
    fn signed_out_already(&self, cx: &App) -> Option<AccountId> {
        let leaving = self.removed.as_ref().map(|(id, _)| id);
        let server = self.chosen_server(cx)?;
        signed_out_with(&self.accounts, &server, &self.text(&self.email, cx))
            .filter(|id| Some(*id) != leaving)
            .cloned()
    }

    fn check_account(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.server == SELF_HOSTED && !web_address(&self.text(&self.server_url, cx)) {
            self.problem = Some("Enter an address that starts with https://.".into());
            self.server_url
                .update(cx, |input, cx| input.focus(window, cx));
        } else if self.chosen_server(cx).is_none() {
            self.problem = Some("Enter the address of your server.".into());
            self.server_url
                .update(cx, |input, cx| input.focus(window, cx));
        } else if !valid_email(&self.text(&self.email, cx)) {
            self.problem = Some("Enter your email address.".into());
            self.email.update(cx, |input, cx| input.focus(window, cx));
        } else if let Some(known) = self.signed_out_already(cx) {
            // It is on this computer since it was last signed in to.
            cx.emit(Request::Show(known));
            return;
        } else {
            self.go(Step::Password, false, window, cx);
            return;
        }
        cx.notify();
    }

    /// Signs in with the master password and `code`, after registering this
    /// computer with `api_key` when there is one.
    fn sign_in(
        &mut self,
        code: Option<LoginCode>,
        api_key: Option<(String, Secret)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let password = Secret::new(self.password.read(cx).value().to_string());
        if password.is_empty() {
            return;
        }
        self.busy = true;
        self.problem = None;
        cx.notify();
        let Some(id) = self.account().or(self.added.as_ref()).cloned() else {
            self.add_then_sign_in(code, api_key, window, cx);
            return;
        };
        let watch = self.watch_sign_in(window, cx);
        self.task = backend::request_network_in(
            window,
            cx,
            move |backend| {
                if let Some((key_id, secret)) = &api_key {
                    backend.register_device(&id, key_id, secret)?;
                }
                backend.sign_in(&id, &password, code.as_ref(), &watch)?;
                Ok(id)
            },
            |this, result, window, cx| {
                match result {
                    Ok(id) => {
                        // Done: the account stays, and the spinner keeps
                        // going until its vault replaces this screen.
                        this.added = None;
                        this.password
                            .update(cx, |password, cx| password.set_value("", window, cx));
                        this.api_key_secret
                            .update(cx, |secret, cx| secret.set_value("", window, cx));
                        cx.emit(Request::SignedIn(id));
                    }
                    Err(error) => this.fail(error, window, cx),
                }
                cx.notify();
            },
        );
    }

    /// Makes the account on this computer, then signs in to it. The account
    /// is noted as soon as it exists, so that it goes again if the sign-in
    /// is abandoned while the server answers.
    fn add_then_sign_in(
        &mut self,
        code: Option<LoginCode>,
        api_key: Option<(String, Secret)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(server) = self.chosen_server(cx) else {
            self.busy = false;
            return;
        };
        let email = self.email(cx);
        // An account made for the same email before going back may still
        // be on its way out.
        let removed = self.removed.take();
        self.task = cx.spawn_in(window, async move |this, cx| {
            if let Some((_, removed)) = removed {
                removed.await.ok();
            }
            let adding = this.update(cx, |_, cx| {
                backend::call(cx, move |backend| backend.add_account(&server, &email))
            });
            let Ok(adding) = adding else { return };
            let result = adding.await;
            this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(id) => {
                        this.added = Some(id);
                        this.sign_in(code, api_key, window, cx);
                    }
                    Err(error) => this.fail(error, window, cx),
                }
                cx.notify();
            })
            .ok();
        });
    }

    fn fail(&mut self, error: Error, window: &mut Window, cx: &mut Context<Self>) {
        self.busy = false;
        let in_browser = self.browser.is_some();
        if in_browser {
            // Back to the step it came from, unless the error has another.
            self.go(self.step.clone(), true, window, cx);
        }
        match error {
            Error::TwoStepRequired { mut methods } if !methods.is_empty() => {
                // The authenticator app first: it needs nothing sent.
                methods.sort_by_key(|method| match method {
                    TwoStepMethod::Authenticator => 0,
                    TwoStepMethod::YubiKey => 1,
                    TwoStepMethod::Email => 2,
                });
                self.method = 0;
                self.go(Step::Verification(methods), false, window, cx);
            }
            Error::RegistrationRequired => self.go(Step::ApiKey, false, window, cx),
            Error::NewDeviceCodeRequired => {
                // Asked for on this step, it is a new code.
                self.email_sent = matches!(self.step, Step::NewDevice);
                self.code
                    .update(cx, |code, cx| code.set_value("", window, cx));
                self.go(Step::NewDevice, false, window, cx);
            }
            // The address was entered on the step before: back there to
            // correct it. The account made for it goes, as on Back.
            Error::WrongServer if self.existing.is_none() => {
                self.abandon_added(cx);
                self.go(Step::Account, true, window, cx);
                self.problem = Some("There's no Bitwarden server at this address.".into());
                if self.server == SELF_HOSTED {
                    self.server_url.update(cx, |input, cx| {
                        input.focus(window, cx);
                        input.select_all(window, cx);
                    });
                }
            }
            error => {
                let emailed = self.code_is_emailed();
                self.problem = Some(match error {
                    // The server doesn't say which: its codes work for a
                    // few minutes.
                    Error::WrongCode if emailed => "That code is wrong or has expired.".into(),
                    Error::AccountExists(_) => "This account is already on this computer.".into(),
                    // No method this version knows.
                    Error::TwoStepUnsupported | Error::TwoStepRequired { .. } => {
                        "This account's two-step login method can't be used here.".into()
                    }
                    ref error => describe(error, in_browser),
                });
                if matches!(
                    error,
                    Error::WrongPassword | Error::WrongCode | Error::WrongApiKey
                ) {
                    self.wrong += 1;
                    // An expired code needs another one.
                    self.email_sent = false;
                    let input = match error {
                        Error::WrongCode => &self.code,
                        Error::WrongApiKey => &self.api_key_secret,
                        _ => &self.password,
                    };
                    input.update(cx, |input, cx| {
                        input.focus(window, cx);
                        input.select_all(window, cx);
                    });
                }
            }
        }
    }

    /// Whether the code to enter is one the server emails.
    fn code_is_emailed(&self) -> bool {
        match &self.step {
            Step::NewDevice => true,
            Step::Verification(methods) => methods.get(self.method) == Some(&TwoStepMethod::Email),
            _ => false,
        }
    }

    fn send_email_code(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.account().or(self.added.as_ref()).cloned() else {
            return;
        };
        let password = Secret::new(self.password.read(cx).value().to_string());
        self.busy = true;
        cx.notify();
        let watch = self.watch_sign_in(window, cx);
        self.task = backend::request_network_in(
            window,
            cx,
            move |backend| backend.send_email_code(&id, &password, &watch),
            |this, result, window, cx| {
                this.busy = false;
                let in_browser = this.browser.is_some();
                if in_browser {
                    this.go(this.step.clone(), true, window, cx);
                }
                match result {
                    Ok(()) => {
                        this.email_sent = true;
                        this.code.update(cx, |code, cx| code.focus(window, cx));
                    }
                    Err(error) => this.problem = Some(describe(&error, in_browser)),
                }
                cx.notify();
            },
        );
    }

    fn render_title(&mut self, cx: &mut Context<Self>) -> (SharedString, Option<AnyElement>) {
        let email = self.email(cx);
        // A sentence takes the column's width, so that a long one wraps.
        let line = |text: String| Some(div().flex_1().min_w_0().child(text).into_any_element());
        if self.browser.is_some() {
            return (
                "Continue in Your Browser".into(),
                line("Sign in on your organization’s page.".into()),
            );
        }
        match &self.step {
            Step::Account if self.first => (
                "Welcome".into(),
                line("Sign in to your Bitwarden or Vaultwarden account.".into()),
            ),
            Step::Account => (
                "Add an Account".into(),
                line("Sign in to another Bitwarden account.".into()),
            ),
            Step::Password if self.existing.is_some() => {
                ("Sign In".into(), Some(self.render_who(email, cx)))
            }
            Step::Password => ("Master Password".into(), line(email)),
            Step::Verification(methods) => {
                let method = methods.get(self.method).copied();
                (
                    "Two-Step Login".into(),
                    line(match method {
                        Some(TwoStepMethod::Email) => format!("Enter the code sent to {email}."),
                        Some(TwoStepMethod::YubiKey) => "Insert your YubiKey and touch it.".into(),
                        _ => "Enter the code from your authenticator app.".into(),
                    }),
                )
            }
            Step::ApiKey => (
                "Personal API Key".into(),
                line(
                    "Your server asks for this account's API key. Find it in the web \
                     vault, in Settings › Security › Keys."
                        .into(),
                ),
            ),
            Step::NewDevice => (
                "Verify This Computer".into(),
                line(format!("Enter the code sent to {email}.")),
            ),
        }
    }

    /// The account's name, which opens the account menu: other accounts to
    /// go to, another to add, or removing this one.
    fn render_who(&mut self, name: String, cx: &mut Context<Self>) -> AnyElement {
        let Some(account) = self.existing.clone() else {
            return div().child(name).into_any_element();
        };
        div()
            .relative()
            .child(
                button("account")
                    .label(name.clone())
                    .trailing_icon(IconName::ChevronsUpDown)
                    .style(ButtonStyle::Flat)
                    .size(px(24.))
                    .accessibility_label(format!("{name}, accounts"))
                    .on_click(
                        cx.listener(|this, _, window, cx| accounts::toggle(this, window, cx)),
                    ),
            )
            .child(accounts::menu(
                self,
                &self.accounts,
                &account.id,
                Opening::BelowCentered,
                cx,
            ))
            .into_any_element()
    }

    /// The sign-in going on in a browser: the page's address, for when none
    /// came up, to copy or to open again.
    fn render_browser(&mut self, page: SsoPage, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = cx.theme();
        let (dim, small) = (theme.colors.text_secondary, theme.metrics.small_text_size);
        let address = SharedString::from(page.address().to_string());
        let copy = address.clone();
        vec![
            card()
                .row(
                    field_row(
                        "sso-address",
                        "Sign-in page",
                        div().truncate().child(address),
                    )
                    .copied(self.address_copied.is(&()))
                    .action(icon(IconName::Copy))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        clipboard::copy_text(&copy, cx);
                        this.address_copied
                            .set((), cx, |this| &mut this.address_copied);
                    })),
                )
                .into_any_element(),
            div()
                .text_size(small)
                .text_color(dim)
                .text_center()
                .child("If the page didn’t open, open it here or copy its address into a browser on this computer.")
                .into_any_element(),
        ]
    }

    fn render_fields(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let shake = motion::shake("sign-in-field", self.wrong, window, cx);
        let shaking =
            |field: AnyElement| div().relative().left(shake).child(field).into_any_element();
        match self.step.clone() {
            Step::Account => {
                let this = cx.entity().downgrade();
                let mut fields = vec![
                    segmented_control("server", SERVERS, self.server)
                        .on_select(move |index, window, cx| {
                            this.update(cx, |this, cx| {
                                this.server = index;
                                this.problem = None;
                                // The address's field appears, and takes the
                                // keyboard; the other choices leave it on the
                                // choice, which the arrow keys move.
                                if index == SELF_HOSTED {
                                    this.server_url
                                        .update(cx, |input, cx| input.focus(window, cx));
                                }
                                cx.notify();
                            })
                            .ok();
                        })
                        .into_any_element(),
                ];
                if self.server == SELF_HOSTED {
                    fields.push(
                        motion::enter(
                            "server-url",
                            div().child(text_field(
                                "server-url",
                                &self.server_url,
                                "Server address",
                            )),
                            point(px(0.), px(-6.)),
                        )
                        .into_any_element(),
                    );
                }
                fields.push(text_field("email", &self.email, "Email address").into_any_element());
                fields
            }
            Step::Password => {
                let mut fields = vec![shaking(
                    text_field("password", &self.password, "Master password").into_any_element(),
                )];
                if self.login_ended() && self.problem.is_none() {
                    let theme = cx.theme();
                    fields.push(
                        div()
                            .text_size(theme.metrics.small_text_size)
                            .text_color(theme.colors.text_secondary)
                            .text_center()
                            .child("The server ended your last sign-in.")
                            .into_any_element(),
                    );
                }
                fields
            }
            Step::Verification(methods) => {
                let mut fields = vec![];
                if methods.len() > 1 {
                    let this = cx.entity().downgrade();
                    fields.push(
                        segmented_control(
                            "method",
                            methods.iter().map(|method| match method {
                                TwoStepMethod::Authenticator => "Authenticator app",
                                TwoStepMethod::Email => "Email",
                                TwoStepMethod::YubiKey => "YubiKey",
                            }),
                            self.method,
                        )
                        .on_select(move |index, window, cx| {
                            this.update(cx, |this, cx| {
                                this.method = index;
                                this.problem = None;
                                this.code.update(cx, |code, cx| code.focus(window, cx));
                                cx.notify();
                            })
                            .ok();
                        })
                        .into_any_element(),
                    );
                }
                fields.push(shaking(
                    text_field("code", &self.code, "Verification code").into_any_element(),
                ));
                if methods.get(self.method) == Some(&TwoStepMethod::Email) {
                    fields.push(self.render_email_code("Email Me a Code", cx));
                }
                fields
            }
            Step::ApiKey => vec![
                text_field("api-key-id", &self.api_key_id, "API key client ID").into_any_element(),
                shaking(
                    text_field(
                        "api-key-secret",
                        &self.api_key_secret,
                        "API key client secret",
                    )
                    .into_any_element(),
                ),
            ],
            Step::NewDevice => vec![
                shaking(text_field("code", &self.code, "Verification code").into_any_element()),
                self.render_email_code("Email Me a New Code", cx),
            ],
        }
    }

    /// The link that has a code emailed, or that one was.
    fn render_email_code(&self, label: &'static str, cx: &mut Context<Self>) -> AnyElement {
        let row = div().h(px(24.)).flex().items_center().justify_center();
        if self.email_sent {
            return row
                .text_color(cx.theme().colors.text_secondary)
                .child("Code sent. Check your email.")
                .into_any_element();
        }
        row.child(
            button("email-code")
                .label(label)
                .style(ButtonStyle::Link)
                .size(px(24.))
                .disabled(self.busy)
                .on_click(cx.listener(|this, _, window, cx| {
                    if matches!(this.step, Step::NewDevice) {
                        // Without a code, the server emails a new one.
                        this.sign_in(None, None, window, cx);
                    } else {
                        this.send_email_code(window, cx);
                    }
                })),
        )
        .into_any_element()
    }
}

impl AccountMenu for SignIn {
    fn menu_open(&self) -> bool {
        self.menu_open
    }

    fn set_menu_open(&mut self, open: bool) {
        self.menu_open = open;
    }

    fn menu_focus(&self) -> &FocusHandle {
        &self.menu_focus
    }

    fn menu_return(&self, cx: &App) -> FocusHandle {
        self.password.read(cx).focus_handle(cx)
    }
}

/// What to say of a sign-in that failed, `in_browser` or before it went on
/// there.
fn describe(error: &Error, in_browser: bool) -> SharedString {
    match error {
        // rbw gave up waiting, or the page sent the person back without
        // signing them in.
        Error::Other(_) | Error::Timeout if in_browser => {
            log::warn!("signing in in the browser: {error}");
            "Signing in wasn't finished in the browser. Try again.".into()
        }
        error => backend::explain(error),
    }
}

/// The server of a choice of [`SERVERS`], with the address typed for a
/// self-hosted one; `None` for an address that is no address, or that
/// isn't a web address.
fn server(choice: usize, url: &str) -> Option<Server> {
    match choice {
        0 => Some(Server::BitwardenCom),
        1 => Some(Server::BitwardenEu),
        _ => {
            if !web_address(url) {
                return None;
            }
            let (scheme, rest) = url
                .trim()
                .split_once("://")
                .map_or(("https", url.trim()), |(scheme, rest)| (scheme, rest));
            let rest = rest.trim_end_matches('/');
            if rest.is_empty() || rest.contains(char::is_whitespace) {
                return None;
            }
            Some(Server::SelfHosted(format!(
                "{}://{rest}",
                scheme.to_ascii_lowercase()
            )))
        }
    }
}

/// Whether a server's address is one on the web: https, or http such as
/// on a local network, or no scheme, which means https. Not a file, a
/// script or anything else a browser would open.
fn web_address(url: &str) -> bool {
    match url.trim().split_once("://") {
        Some((scheme, _)) => {
            scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http")
        }
        // A colon before any slash is a scheme too, as in javascript:.
        None => !url
            .trim()
            .split('/')
            .next()
            .is_some_and(|start| start.contains(':') && !port_only(start)),
    }
}

/// Whether `start`, with a colon, is a host and a port, as in
/// vault.example.com:8443.
fn port_only(start: &str) -> bool {
    start
        .rsplit_once(':')
        .is_some_and(|(host, port)| !host.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
}

/// The account of `accounts` with this server and email, if it is signed
/// out.
fn signed_out_with<'a>(
    accounts: &'a [Account],
    server: &Server,
    email: &str,
) -> Option<&'a AccountId> {
    accounts
        .iter()
        .find(|account| {
            account.state == LockState::SignedOut
                && account.server == *server
                && account
                    .email
                    .as_deref()
                    .is_some_and(|known| known.eq_ignore_ascii_case(email))
        })
        .map(|account| &account.id)
}

fn valid_email(email: &str) -> bool {
    email
        .split_once('@')
        .is_some_and(|(name, domain)| !name.is_empty() && !domain.is_empty())
        && !email.contains(char::is_whitespace)
}

impl Render for SignIn {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (title, subtitle) = self.render_title(cx);
        let fields = match self.browser.clone() {
            Some(page) => self.render_browser(page, cx),
            None => self.render_fields(window, cx),
        };
        let theme = cx.theme();
        let dim = theme.colors.text_secondary;
        let action = match self.step {
            Step::Account => "Continue",
            Step::Password => "Sign In",
            Step::Verification(_) | Step::NewDevice => "Verify",
            Step::ApiKey => "Sign In",
        };
        // Equal halves, like an alert's buttons; alone, the action fills the
        // row.
        let buttons = div().mt(px(4.)).flex().gap(px(8.));
        let buttons = if let Some(page) = &self.browser {
            let address = page.address().to_string();
            buttons
                .child(div().flex_1().child(
                    button("cancel").label("Cancel").wide().on_click(
                        cx.listener(|this, _, window, cx| this.cancel_browser(window, cx)),
                    ),
                ))
                .child(
                    div().flex_1().child(
                        button("open-page")
                            .label("Open Page")
                            .wide()
                            .on_click(move |_, _, cx| cx.open_url(&address)),
                    ),
                )
        } else {
            buttons
                .when(self.can_go_back(), |d| {
                    d.child(
                        div().flex_1().child(
                            button("back")
                                .label("Back")
                                .wide()
                                .disabled(self.busy)
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.back(&Back, window, cx)),
                                ),
                        ),
                    )
                })
                .child(
                    div().flex_1().child(
                        button("next")
                            .label(action)
                            .style(ButtonStyle::Primary)
                            .wide()
                            .busy(self.busy)
                            .on_click(cx.listener(|this, _, window, cx| this.next(window, cx))),
                    ),
                )
        };
        let slide = if self.went_back { px(-14.) } else { px(14.) };
        let step = motion::enter(
            ("sign-in-step", self.generation),
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(10.))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .text_center()
                        .mb(px(8.))
                        .child(screen_title(title))
                        .child(
                            div()
                                .mt(px(3.))
                                .min_h(px(24.))
                                .w_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_color(dim)
                                .children(subtitle),
                        ),
                )
                .children(fields)
                // The message has a line of its own, so that it moves
                // nothing when it appears.
                .child(
                    div()
                        .min_h(px(18.))
                        .flex()
                        .justify_center()
                        .text_center()
                        .children(
                            self.problem
                                .clone()
                                .map(|problem| field_error(problem, cx).min_w_0()),
                        ),
                )
                .child(buttons),
            point(slide, px(0.)),
        );
        // The column keeps its height from step to step, so that the icon
        // and the title stay where they are.
        let content = div()
            .key_context(CONTEXT)
            .on_action(cx.listener(Self::back))
            // No field has the keyboard while the browser does its part.
            .when(self.browser.is_some(), |d| {
                d.track_focus(&self.browser_focus)
            })
            .w(px(320.))
            .h(px(340.))
            .flex()
            .flex_col()
            .items_center()
            .child(app_icon(cx))
            .child(div().mt(px(16.)).w_full().child(step));
        chrome::plain_screen("sign-in", content, window, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_self_hosted_address_takes_https_by_default() {
        let hosted = |url| server(SELF_HOSTED, url);
        assert_eq!(server(0, "ignored"), Some(Server::BitwardenCom));
        assert_eq!(
            hosted("vault.example.com/"),
            Some(Server::SelfHosted("https://vault.example.com".into()))
        );
        assert_eq!(
            hosted("http://10.0.0.2:8080"),
            Some(Server::SelfHosted("http://10.0.0.2:8080".into()))
        );
        assert_eq!(
            hosted("HTTPS://vault.example.com:8443"),
            Some(Server::SelfHosted("https://vault.example.com:8443".into()))
        );
        assert_eq!(
            hosted("vault.example.com:8443"),
            Some(Server::SelfHosted("https://vault.example.com:8443".into()))
        );
        for nothing in ["", "https://", "vault example.com"] {
            assert_eq!(hosted(nothing), None, "{nothing}");
        }
    }

    #[test]
    fn an_unfinished_browser_sign_in_says_so() {
        let failed = Error::Other("the SSO login didn't finish".into());
        for error in [&failed, &Error::Timeout] {
            assert!(describe(error, true).contains("in the browser"));
            assert_eq!(describe(error, false), backend::describe(error));
        }
        let offline = Error::Offline;
        assert_eq!(describe(&offline, true), backend::describe(&offline));
    }

    #[test]
    fn a_server_is_only_on_the_web() {
        let hosted = |url| server(SELF_HOSTED, url);
        for elsewhere in [
            "file:///etc/passwd",
            "javascript://alert(1)",
            "javascript:alert(1)",
            "ftp://vault.example.com",
            "data:text/html,hi",
        ] {
            assert_eq!(hosted(elsewhere), None, "{elsewhere}");
            assert!(!web_address(elsewhere), "{elsewhere}");
        }
    }

    #[test]
    fn adding_a_signed_out_account_finds_it() {
        let account = |profile: &str, server, state| Account {
            id: AccountId::new(profile),
            email: Some("alex@example.com".into()),
            server,
            state,
            touch_id_ready: false,
            last_sync: None,
            sync_error: None,
        };
        let hosted = Server::SelfHosted("https://vault.example.com".into());
        let accounts = [
            account("home", Server::BitwardenCom, LockState::Locked),
            account("work", hosted.clone(), LockState::SignedOut),
        ];
        let find = |server, email| signed_out_with(&accounts, server, email);
        assert_eq!(find(&hosted, "ALEX@example.com"), Some(&accounts[1].id));
        assert_eq!(find(&hosted, "sam@example.com"), None);
        assert_eq!(find(&Server::BitwardenEu, "alex@example.com"), None);
        // signed in to: it can't be added
        assert_eq!(find(&Server::BitwardenCom, "alex@example.com"), None);
    }

    #[test]
    fn an_email_has_a_name_and_a_domain() {
        assert!(valid_email("alex@example.com"));
        for invalid in ["alex", "@example.com", "alex@", "alex @example.com"] {
            assert!(!valid_email(invalid), "{invalid}");
        }
    }
}
