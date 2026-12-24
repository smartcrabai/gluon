//! Model-based tests: replays traces of `specs/auth_session.qnt` against the email OTP and
//! session service.
//!
//! Every step of a trace makes the calls that a request makes on [`Auth`], with a test clock, a
//! test mailbox and a cookie store. The answer and everything stored that has not expired are
//! then compared with the specification. Needs Quint on `PATH` and Docker for the PostgreSQL
//! store: `bash scripts/check-auth-mbt.sh`.
#![cfg(feature = "auth")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common/auth/mod.rs"]
mod auth_fixture;

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use auth_fixture::{Mailbox, TestClock, config};
use gluon::auth::{
    Auth, AuthConfig, AuthContext, AuthError, AuthStore, AuthUser, Clock, EmailSender,
    MemoryAuthStore, OtpChallenge, OtpEmail, PostgresAuthStore, StoreData, StoredRate, UserId,
};
use quint_connect::{Driver, State, Step, quint_run, switch};
use serde::Deserialize;
use testcontainers_modules::{
    postgres::Postgres,
    testcontainers::{ContainerAsync, runners::AsyncRunner},
};
use time::{Duration, OffsetDateTime};
use tokio::runtime::Runtime;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinHandle;
use tower_sessions::{MemoryStore, Session, session::Id};

/// One unit of the specification's clock.
const TICK: Duration = Duration::minutes(1);
const COPY: &str = "copy";
const LOGIN_KEY: &str = "__gluon_auth";

#[derive(Debug, Default, Deserialize, PartialEq)]
struct Challenge {
    email: String,
    browser: String,
    attempts: i64,
    expires: i64,
}

#[derive(Debug, Default, Deserialize, PartialEq)]
struct Rate {
    count: u32,
    expires: i64,
}

#[derive(Debug, Default, Deserialize, PartialEq)]
struct Login {
    user: String,
    authenticated: i64,
    seen: i64,
}

/// The part of the specification state that callers and the stores can see.
#[derive(Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct SpecState {
    answer: String,
    enabled_users: BTreeMap<String, bool>,
    challenges: BTreeMap<usize, Challenge>,
    destinations: BTreeMap<String, Rate>,
    source: Rate,
    logins: BTreeMap<usize, Login>,
    cookies: BTreeMap<String, usize>,
}

/// Holds a sign-in between accepting its code and storing its login.
struct PausingStore {
    inner: Arc<dyn AuthStore>,
    pause: AtomicBool,
    reached: mpsc::UnboundedSender<()>,
    resume: Notify,
}

#[async_trait]
impl AuthStore for PausingStore {
    async fn prepare_capacity(&self, now: OffsetDateTime) -> Result<(), AuthError> {
        if self.pause.swap(false, Ordering::SeqCst) {
            self.reached.send(()).unwrap();
            self.resume.notified().await;
        }
        self.inner.prepare_capacity(now).await
    }

    async fn transact(
        &self,
        operation: &mut (
                 dyn for<'data> FnMut(&'data mut StoreData) -> Result<(), AuthError> + Send
             ),
    ) -> Result<(), AuthError> {
        self.inner.transact(operation).await
    }
}

/// An email that has reached the mail server, which has not answered yet.
struct Delivery {
    email: OtpEmail,
    accept: oneshot::Sender<bool>,
}

struct PausingSender {
    reached: mpsc::UnboundedSender<()>,
    started: Mutex<Option<Delivery>>,
}

#[async_trait]
impl EmailSender for PausingSender {
    async fn send(&self, email: OtpEmail) -> Result<(), AuthError> {
        let (accept, accepted) = oneshot::channel();
        *self.started.lock().unwrap() = Some(Delivery { email, accept });
        self.reached.send(()).unwrap();
        if accepted.await.unwrap() {
            Ok(())
        } else {
            Err(AuthError {
                code: "delivery_failed",
            })
        }
    }
}

struct SignIn {
    browser: String,
    task: JoinHandle<(AuthContext, Result<AuthUser, AuthError>)>,
}

struct Sending {
    task: JoinHandle<Result<OtpChallenge, AuthError>>,
    accept: oneshot::Sender<bool>,
}

/// Runs `task` until it ends or reaches a pause.
async fn until_pause<T>(
    task: &mut JoinHandle<T>,
    reached: &mut mpsc::UnboundedReceiver<()>,
) -> Option<T> {
    tokio::select! {
        biased;
        Some(()) = reached.recv() => None,
        done = task => Some(done.unwrap()),
    }
}

/// One deployment of the service, from the `init` of a trace on.
struct World {
    auth: Arc<Auth>,
    store: Arc<PausingStore>,
    clock: Arc<TestClock>,
    start: OffsetDateTime,
    sender: Arc<PausingSender>,
    reached: mpsc::UnboundedReceiver<()>,
    sessions: Arc<MemoryStore>,
    /// Session cookie of each browser.
    browsers: HashMap<String, Option<Id>>,
    /// A session loaded from a copied cookie, as in a request that is still running.
    copy: Option<Session>,
    /// Emails and browsers of the challenges; number `n` of the specification is at `n - 1`.
    challenges: Vec<(OtpEmail, String)>,
    /// Login IDs, numbered in the same way.
    logins: Vec<String>,
    sending: BTreeMap<usize, Sending>,
    sign_in: Option<SignIn>,
    answer: String,
}

fn address(email: &str, browser: &str) -> String {
    // The domain is case-insensitive, and pasted addresses bring blanks along.
    if browser == "phone" {
        format!(" {email}@EXAMPLE.test ")
    } else {
        format!("{email}@example.test")
    }
}

fn wrong(code: &str) -> String {
    let (head, last) = code.split_at(code.len() - 1);
    format!("{head}{}", if last == "0" { "1" } else { "0" })
}

fn mailbox(address: &str) -> String {
    address.strip_suffix("@example.test").unwrap().to_owned()
}

async fn login_id(session: &Session) -> Option<String> {
    let login: Option<serde_json::Value> = session.get(LOGIN_KEY).await.unwrap();
    login.map(|login| login["id"].as_str().unwrap().to_owned())
}

impl World {
    async fn new(inner: Arc<dyn AuthStore>) -> Self {
        let (sent, reached) = mpsc::unbounded_channel();
        let store = Arc::new(PausingStore {
            inner,
            pause: AtomicBool::new(false),
            reached: sent.clone(),
            resume: Notify::new(),
        });
        let sender = Arc::new(PausingSender {
            reached: sent,
            started: Mutex::new(None),
        });
        let clock = Arc::new(TestClock::new());
        let mut config: AuthConfig = config(clock.clone(), Arc::new(Mailbox::default()));
        config.store = Some(store.clone());
        config.idle_timeout = TICK * 3;
        config.absolute_timeout = TICK * 4;
        let otp = config.email_otp.as_mut().unwrap();
        otp.sender = sender.clone();
        otp.ttl = TICK * 3;
        otp.max_attempts = 2;
        otp.resend_interval = TICK;
        otp.destination_limit = 3;
        otp.source_limit = 5;
        otp.rate_window = TICK * 6;
        Self {
            auth: Arc::new(Auth::new(config, None).await.unwrap()),
            store,
            start: clock.now(),
            clock,
            sender,
            reached,
            sessions: Arc::new(MemoryStore::default()),
            browsers: HashMap::from([("laptop".to_owned(), None), ("phone".to_owned(), None)]),
            copy: None,
            challenges: Vec::new(),
            logins: Vec::new(),
            sending: BTreeMap::new(),
            sign_in: None,
            answer: String::new(),
        }
    }

    /// The context that a new request with this cookie gets.
    fn context(&self, cookie: &str) -> AuthContext {
        let session = if cookie == COPY {
            self.copy.clone().unwrap_or_else(|| self.session(None))
        } else {
            self.session(self.browsers[cookie])
        };
        AuthContext {
            session,
            source: "192.0.2.10".parse().unwrap(),
            browser_binding: cookie.to_owned(),
        }
    }

    fn session(&self, id: Option<Id>) -> Session {
        Session::new(id, self.sessions.clone(), None)
    }

    /// Keeps the cookie that the response to a request sets.
    fn keep_cookie(&mut self, cookie: &str, context: &AuthContext) {
        if cookie != COPY {
            self.browsers
                .insert(cookie.to_owned(), context.session.id());
        }
    }

    async fn request_otp(&mut self, browser: &str, email: &str) {
        let (auth, context) = (self.auth.clone(), self.context(browser));
        let address = address(email, browser);
        let mut task =
            tokio::spawn(async move { auth.request_email_otp(&context, &address).await });
        if let Some(result) = until_pause(&mut task, &mut self.reached).await {
            result.unwrap_err().code.clone_into(&mut self.answer);
            return;
        }
        let Delivery { email, accept } = self.sender.started.lock().unwrap().take().unwrap();
        self.challenges.push((email, browser.to_owned()));
        self.sending
            .insert(self.challenges.len(), Sending { task, accept });
        "sending".clone_into(&mut self.answer);
    }

    async fn deliver(&mut self, challenge: usize, accepted: bool) {
        let Sending { task, accept } = self.sending.remove(&challenge).unwrap();
        accept.send(accepted).unwrap();
        self.answer = match task.await.unwrap() {
            Ok(answer) => {
                let (email, _) = &self.challenges[challenge - 1];
                assert_eq!(answer.challenge_id, email.challenge_id);
                "sent".to_owned()
            }
            Err(error) => error.code.to_owned(),
        };
    }

    async fn verify(&mut self, browser: &str, challenge: usize, correct: bool) {
        let (id, code) = match self.challenges.get(challenge - 1) {
            Some((email, _)) => (email.challenge_id.clone(), email.code.clone()),
            None => ("unknown".to_owned(), "00000000".to_owned()),
        };
        let code = if correct { code } else { wrong(&code) };
        let (auth, context) = (self.auth.clone(), self.context(browser));
        self.store.pause.store(true, Ordering::SeqCst);
        let mut task = tokio::spawn(async move {
            let result = auth.verify_email_otp(&context, &id, &code).await;
            (context, result)
        });
        if let Some((context, result)) = until_pause(&mut task, &mut self.reached).await {
            self.store.pause.store(false, Ordering::SeqCst);
            self.keep_cookie(browser, &context);
            result.unwrap_err().code.clone_into(&mut self.answer);
            return;
        }
        // The browser's session is gone already; its next cookie comes with the answer.
        self.browsers.insert(browser.to_owned(), None);
        self.sign_in = Some(SignIn {
            browser: browser.to_owned(),
            task,
        });
        "signing in".clone_into(&mut self.answer);
    }

    async fn finish_sign_in(&mut self) {
        let SignIn { browser, task } = self.sign_in.take().unwrap();
        self.store.resume.notify_one();
        let (context, result) = task.await.unwrap();
        self.keep_cookie(&browser, &context);
        self.answer = match result {
            Ok(user) => {
                let id = login_id(&context.session).await.unwrap();
                assert!(!self.logins.contains(&id), "login ID reused");
                self.logins.push(id);
                self.name(&user).await
            }
            Err(error) => error.code.to_owned(),
        };
    }

    async fn current_user(&mut self, cookie: &str) {
        let context = self.context(cookie);
        let user = self.auth.current_user(&context).await.unwrap();
        self.keep_cookie(cookie, &context);
        self.answer = match user {
            Some(user) => self.name(&user).await,
            None => "anonymous".to_owned(),
        };
    }

    async fn logout(&mut self, cookie: &str) {
        let context = self.context(cookie);
        self.auth.logout(&context).await.unwrap();
        self.keep_cookie(cookie, &context);
        "logged out".clone_into(&mut self.answer);
    }

    async fn load_copy(&mut self, id: Option<Id>) {
        let session = self.session(id);
        // Reads the record now, as a request that uses the session does.
        login_id(&session).await.expect("the cookie has a session");
        self.copy = Some(session);
    }

    async fn late_write(&mut self) {
        let session = self.copy.clone().unwrap();
        session.insert("late", true).await.unwrap();
        session.save().await.unwrap();
        self.load_copy(session.id()).await;
    }

    async fn set_user_enabled(&mut self, email: &str, allowed: bool) {
        let data = self.data().await;
        let id = &data.identities[&format!("email-otp:{email}@example.test")];
        let user = UserId(id.clone());
        self.auth_store()
            .set_user_enabled(&user, allowed)
            .await
            .unwrap();
    }

    async fn cleanup(&mut self) {
        let now = self.clock.now();
        self.auth_store().cleanup_expired(now).await.unwrap();
        let data = self.data().await;
        assert!(data.challenges.values().all(|item| item.expires > now));
        assert!(data.rates.values().all(|item| item.expires > now));
        assert!(
            data.logins
                .values()
                .all(|item| item.idle_expires > now && item.absolute_expires > now)
        );
    }

    fn auth_store(&self) -> &dyn AuthStore {
        self.store.inner.as_ref()
    }

    async fn data(&self) -> StoreData {
        let mut copy = StoreData::default();
        self.auth_store()
            .transact(&mut |data| {
                copy = data.clone();
                Ok(())
            })
            .await
            .unwrap();
        copy
    }

    async fn name(&self, user: &AuthUser) -> String {
        user_name(&self.data().await, &user.id.0)
    }

    fn tick(&self, at: OffsetDateTime) -> i64 {
        assert_eq!((at - self.start).whole_seconds() % 60, 0);
        (at - self.start).whole_minutes()
    }

    fn rate(&self, data: &StoreData, key: &str) -> Rate {
        match data.rates.get(key) {
            Some(StoredRate { count, expires }) if *expires > self.clock.now() => Rate {
                count: *count,
                expires: self.tick(*expires),
            },
            _ => Rate::default(),
        }
    }

    async fn login_number(&self, session: &Session) -> usize {
        match login_id(session).await {
            Some(id) => 1 + self.logins.iter().position(|known| *known == id).unwrap(),
            None => 0,
        }
    }

    async fn state(&self) -> SpecState {
        let (data, now) = (self.data().await, self.clock.now());
        assert_eq!(data.users.len(), data.identities.len());
        let mut state = SpecState {
            answer: self.answer.clone(),
            source: self.rate(&data, "otp-source:192.0.2.10"),
            ..SpecState::default()
        };
        for id in data.identities.values() {
            state
                .enabled_users
                .insert(user_name(&data, id), data.users[id].enabled);
        }
        for email in ["alice", "bob"] {
            let rate = self.rate(&data, &format!("otp-destination:{email}@example.test"));
            state.destinations.insert(email.to_owned(), rate);
        }
        for (id, item) in data.challenges.iter().filter(|(_, c)| c.expires > now) {
            let known = |(email, _): &(OtpEmail, String)| email.challenge_id == *id;
            let number = 1 + self.challenges.iter().position(known).unwrap();
            let challenge = Challenge {
                email: mailbox(item.data["email"].as_str().unwrap()),
                browser: item.binding.clone(),
                attempts: item.data["attempts"].as_i64().unwrap(),
                expires: self.tick(item.expires),
            };
            state.challenges.insert(number, challenge);
        }
        for (id, item) in &data.logins {
            if item.idle_expires <= now || item.absolute_expires <= now {
                continue;
            }
            let number = 1 + self.logins.iter().position(|known| known == id).unwrap();
            let login = Login {
                user: user_name(&data, &item.user),
                authenticated: self.tick(item.authenticated),
                seen: self.tick(item.last_seen),
            };
            state.logins.insert(number, login);
        }
        for browser in ["laptop", "phone", COPY] {
            let session = self.context(browser).session;
            let number = self.login_number(&session).await;
            state.cookies.insert(browser.to_owned(), number);
        }
        state
    }
}

impl Drop for World {
    /// A trace can end while requests are paused; they must not go on in the next one.
    fn drop(&mut self) {
        for sending in self.sending.values() {
            sending.task.abort();
        }
        if let Some(sign_in) = &self.sign_in {
            sign_in.task.abort();
        }
    }
}

/// The mailbox of a user, which has exactly one identity here.
fn user_name(data: &StoreData, id: &str) -> String {
    let mut keys = data.identities.iter().filter(|(_, user)| *user == id);
    let (key, _) = keys.next().expect("user has an identity");
    assert!(keys.next().is_none(), "two mailboxes share a user");
    mailbox(key.strip_prefix("email-otp:").unwrap())
}

struct Database {
    pool: sqlx::PgPool,
    _container: ContainerAsync<Postgres>,
}

impl Database {
    async fn start() -> Self {
        let container = Postgres::default()
            .start()
            .await
            .expect("start postgres, Docker is required");
        let port = container.get_host_port_ipv4(5432).await.unwrap();
        let url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres");
        let pool = sqlx::PgPool::connect(&url).await.unwrap();
        PostgresAuthStore::new(pool.clone())
            .migrate()
            .await
            .unwrap();
        Self {
            pool,
            _container: container,
        }
    }

    async fn empty_store(&self) -> Arc<dyn AuthStore> {
        let store = PostgresAuthStore::new(self.pool.clone());
        store
            .transact(&mut |data| {
                *data = StoreData::default();
                Ok(())
            })
            .await
            .unwrap();
        Arc::new(store)
    }
}

struct AuthDriver {
    world: Option<World>,
    database: Option<Database>,
    runtime: Runtime,
}

impl AuthDriver {
    fn new(postgres: bool) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let database = postgres.then(|| runtime.block_on(Database::start()));
        Self {
            world: None,
            database,
            runtime,
        }
    }

    fn init(&mut self) {
        self.world = Some(self.runtime.block_on(async {
            let store = match &self.database {
                Some(database) => database.empty_store().await,
                None => Arc::new(MemoryAuthStore::new(1024)),
            };
            World::new(store).await
        }));
    }

    fn run<'a, F: Future<Output = ()>>(&'a mut self, step: impl FnOnce(&'a mut World) -> F) {
        let world = self.world.as_mut().expect("the trace starts with init");
        world.answer.clear();
        self.runtime.block_on(step(world));
    }
}

impl Drop for AuthDriver {
    fn drop(&mut self) {
        // Stopping the container needs the runtime.
        let database = self.database.take();
        self.runtime.block_on(async move { drop(database) });
    }
}

impl Driver for AuthDriver {
    type State = SpecState;

    fn step(&mut self, step: &Step) -> quint_connect::Result {
        switch!(step {
            init => self.init(),
            requestOtp(browser: String, email: String) => {
                self.run(async |world| world.request_otp(&browser, &email).await);
            },
            delivered(challenge: usize) => {
                self.run(async |world| world.deliver(challenge, true).await);
            },
            deliveryFails(challenge: usize) => {
                self.run(async |world| world.deliver(challenge, false).await);
            },
            verify(browser: String, challenge: usize, correct: bool) => {
                self.run(async |world| world.verify(&browser, challenge, correct).await);
            },
            verifyHere(challenge: usize, correct: bool) => {
                self.run(async |world| {
                    let browser = world.challenges[challenge - 1].1.clone();
                    world.verify(&browser, challenge, correct).await;
                });
            },
            verifyElsewhere(other: String, challenge: usize) => {
                self.run(async |world| world.verify(&other, challenge, true).await);
            },
            finishSignIn => self.run(async |world| world.finish_sign_in().await),
            currentUser(cookie: String) => {
                self.run(async |world| world.current_user(&cookie).await);
            },
            logout(cookie: String) => self.run(async |world| world.logout(&cookie).await),
            copyCookie(browser: String) => {
                self.run(async |world| world.load_copy(world.browsers[&browser]).await);
            },
            lateWrite => self.run(async |world| world.late_write().await),
            setUserEnabled(email: String, allowed: bool) => {
                self.run(async |world| world.set_user_enabled(&email, allowed).await);
            },
            cleanupExpired => self.run(async |world| world.cleanup().await),
            advanceTime => self.run(async |world| world.clock.advance(TICK)),
        })
    }
}

impl State<AuthDriver> for SpecState {
    fn from_driver(driver: &AuthDriver) -> quint_connect::Result<Self> {
        let world = driver.world.as_ref().expect("the trace starts with init");
        Ok(driver.runtime.block_on(world.state()))
    }
}

// The seeds are fixed so that CI is reproducible. Change them locally to explore other traces.
#[quint_run(
    spec = "tests/specs/auth_session.qnt",
    step = "replayStep",
    max_samples = 300,
    max_steps = 40,
    seed = "211"
)]
#[ignore = "requires Quint; run `bash scripts/check-auth-mbt.sh`"]
fn memory_store_follows_the_specification() -> impl Driver {
    AuthDriver::new(false)
}

#[quint_run(
    spec = "tests/specs/auth_session.qnt",
    step = "replayStep",
    max_samples = 100,
    max_steps = 40,
    seed = "212"
)]
#[ignore = "requires Quint and Docker; run `bash scripts/check-auth-mbt.sh`"]
fn postgres_store_follows_the_specification() -> impl Driver {
    AuthDriver::new(true)
}
