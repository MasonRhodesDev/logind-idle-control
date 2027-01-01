use std::io::{BufRead, BufReader, ErrorKind, Read};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use zbus::message::Header;
use zbus::{
    connection, interface, Connection, MatchRule, MessageStream, OwnedFd, OwnedObjectPath,
    OwnedVariant,
};

const CONTROL: &str = "com.logind.IdleControl";
const CONTROL_PATH: &str = "/com/logind/IdleControl/session_t1";
const DESKTOP: FakeSession = FakeSession::new("t1", "wayland", "active");
const OTHER_DESKTOP: FakeSession = FakeSession::new("t2", "wayland", "online");
const TEXT_LOGIN: FakeSession = FakeSession::new("t3", "tty", "active");
const ANOTHER_USERS_DESKTOP: FakeSession = FakeSession::new("t4", "wayland", "active");
const SCREENSAVER: &str = "org.freedesktop.ScreenSaver";
const DEADLINE: Duration = Duration::from_secs(20);
const CLI: &str = env!("CARGO_BIN_EXE_logind-idle-control");
const NOTE: &str = "Only the logind inhibitor is held. No org.freedesktop.ScreenSaver provider accepted the request, so idle daemons such as hypridle may still act.\n";
const UNCHECKED: &str =
    "Could not check the ScreenSaver inhibit. The running daemon may be older than this command.\n";

async fn eventually<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = Instant::now() + DEADLINE;
    while !check().await {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "lic-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        for sub in ["config", "run"] {
            std::fs::create_dir_all(path.join(sub)).expect("temp dir");
        }
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[derive(Default)]
struct Held(Vec<UnixStream>);

impl Held {
    fn all_released(&mut self) -> bool {
        self.0
            .iter_mut()
            .all(|peer| matches!(peer.read(&mut [0]), Ok(0)))
    }
}

#[derive(Clone, Copy)]
struct FakeSession {
    id: &'static str,
    session_type: &'static str,
    state: &'static str,
}

impl FakeSession {
    const fn new(id: &'static str, session_type: &'static str, state: &'static str) -> Self {
        Self {
            id,
            session_type,
            state,
        }
    }

    fn path(&self) -> OwnedObjectPath {
        OwnedObjectPath::try_from(format!("/org/freedesktop/login1/session/{}", self.id)).unwrap()
    }
}

struct StubManager {
    held: Arc<Mutex<Held>>,
    caller: Arc<Mutex<FakeSession>>,
}

#[interface(name = "org.freedesktop.login1.Manager")]
impl StubManager {
    #[zbus(name = "GetSessionByPID")]
    fn get_session_by_pid(&self, _pid: u32) -> OwnedObjectPath {
        self.caller.lock().unwrap().path()
    }

    fn get_session(&self, id: &str) -> zbus::fdo::Result<OwnedObjectPath> {
        [DESKTOP, OTHER_DESKTOP, TEXT_LOGIN]
            .iter()
            .find(|session| session.id == id)
            .map(FakeSession::path)
            .ok_or_else(|| zbus::fdo::Error::Failed("no such session".into()))
    }

    fn list_sessions(&self) -> Vec<(String, u32, String, String, OwnedObjectPath)> {
        let uid = nix::unistd::getuid().as_raw();
        [
            (ANOTHER_USERS_DESKTOP, uid + 1),
            (TEXT_LOGIN, uid),
            (OTHER_DESKTOP, uid),
            (DESKTOP, uid),
        ]
        .map(|(session, owner)| {
            (
                session.id.into(),
                owner,
                "user".into(),
                "".into(),
                session.path(),
            )
        })
        .into()
    }

    fn inhibit(&self, _what: &str, _who: &str, _why: &str, _mode: &str) -> OwnedFd {
        let (held, peer) = UnixStream::pair().expect("socket pair");
        peer.set_nonblocking(true).expect("nonblocking");
        self.held.lock().unwrap().0.push(peer);
        std::os::fd::OwnedFd::from(held).into()
    }
}

#[interface(name = "org.freedesktop.login1.Session")]
impl FakeSession {
    #[zbus(property, name = "Id")]
    fn session_id(&self) -> String {
        self.id.into()
    }

    #[zbus(property, name = "Type")]
    fn kind(&self) -> String {
        self.session_type.into()
    }

    #[zbus(property, name = "State")]
    fn current_state(&self) -> String {
        self.state.into()
    }

    #[zbus(property)]
    fn class(&self) -> String {
        "user".into()
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Answer {
    Accept,
    Refuse,
    Never,
}

struct Ledger {
    answer: Answer,
    callers: Vec<String>,
    returned: Vec<u32>,
}

struct StubScreenSaver(Arc<Mutex<Ledger>>);

#[interface(name = "org.freedesktop.ScreenSaver")]
impl StubScreenSaver {
    async fn inhibit(
        &self,
        #[zbus(header)] header: Header<'_>,
        _application_name: String,
        _reason_for_inhibit: String,
    ) -> zbus::fdo::Result<u32> {
        let answer = {
            let mut ledger = self.0.lock().unwrap();
            ledger.callers.push(header.sender().unwrap().to_string());
            ledger.answer
        };
        match answer {
            Answer::Accept => Ok(4242),
            Answer::Refuse => Err(zbus::fdo::Error::Failed("refused".into())),
            Answer::Never => std::future::pending().await,
        }
    }

    fn un_inhibit(&self, cookie: u32) {
        self.0.lock().unwrap().returned.push(cookie);
    }
}

struct Provider {
    connection: Connection,
    ledger: Arc<Mutex<Ledger>>,
}

impl Provider {
    fn calls(&self) -> usize {
        self.ledger.lock().unwrap().callers.len()
    }

    fn returned(&self) -> Vec<u32> {
        self.ledger.lock().unwrap().returned.clone()
    }

    fn answer(&self, answer: Answer) {
        self.ledger.lock().unwrap().answer = answer;
    }
}

#[derive(Default)]
struct Signals {
    state_changed: Vec<bool>,
    coverage: Vec<String>,
}

struct Rig {
    address: String,
    observer: Connection,
    signals: Arc<Mutex<Signals>>,
    held: Arc<Mutex<Held>>,
    caller: Arc<Mutex<FakeSession>>,
    _logind: Connection,
    _bus: Process,
    dir: TempDir,
}

impl Rig {
    async fn start() -> Option<Self> {
        let dir = TempDir::new();
        let config = dir.0.join("bus.conf");
        std::fs::write(
            &config,
            format!(
                r#"<busconfig>
  <type>session</type>
  <listen>unix:path={}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#,
                dir.0.join("bus").display()
            ),
        )
        .expect("bus config");

        let spawned = Command::new("dbus-daemon")
            .arg(format!("--config-file={}", config.display()))
            .args(["--nofork", "--print-address"])
            .stdout(Stdio::piped())
            .spawn();
        let mut bus = match spawned {
            Ok(child) => Process(child),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                eprintln!("no dbus-daemon to provide a private bus; skipping");
                return None;
            }
            Err(e) => panic!("dbus-daemon: {e}"),
        };
        let mut address = String::new();
        BufReader::new(bus.0.stdout.take().unwrap())
            .read_line(&mut address)
            .expect("bus address");
        let address = address.trim().to_owned();
        assert!(address.starts_with("unix:"), "bus did not start");

        let held = Arc::new(Mutex::new(Held::default()));
        let caller = Arc::new(Mutex::new(DESKTOP));
        let manager = StubManager {
            held: Arc::clone(&held),
            caller: Arc::clone(&caller),
        };
        let logind = connection::Builder::address(address.as_str())
            .name("org.freedesktop.login1")
            .serve_at("/org/freedesktop/login1", manager)
            .serve_at(DESKTOP.path(), DESKTOP)
            .serve_at(OTHER_DESKTOP.path(), OTHER_DESKTOP)
            .serve_at(TEXT_LOGIN.path(), TEXT_LOGIN)
            .serve_at(ANOTHER_USERS_DESKTOP.path(), ANOTHER_USERS_DESKTOP)
            .build()
            .await
            .expect("stub logind");

        let observer = connect(&address).await;
        let signals = Arc::new(Mutex::new(Signals::default()));
        record_signals(&observer, Arc::clone(&signals)).await;

        Some(Self {
            address,
            observer,
            signals,
            held,
            caller,
            _logind: logind,
            _bus: bus,
            dir,
        })
    }

    fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("HOME", &self.dir.0)
            .env("XDG_CONFIG_HOME", self.dir.0.join("config"))
            .env("XDG_RUNTIME_DIR", self.dir.0.join("run"))
            .env("DBUS_SESSION_BUS_ADDRESS", &self.address)
            .env("DBUS_SYSTEM_BUS_ADDRESS", &self.address);
        command
    }

    fn spawn(&self, program: &str, args: &[&str]) -> Process {
        Process(
            self.command(program)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn"),
        )
    }

    async fn daemon(&self) -> Process {
        let daemon = self.spawn(CLI, &["daemon"]);
        eventually("the daemon to own its name", || self.owned(CONTROL)).await;
        daemon
    }

    async fn owned(&self, name: &str) -> bool {
        zbus::fdo::DBusProxy::new(&self.observer)
            .await
            .unwrap()
            .name_has_owner(name.try_into().unwrap())
            .await
            .unwrap()
    }

    fn callers_are_in(&self, session: FakeSession) {
        *self.caller.lock().unwrap() = session;
    }

    async fn cli(&self, arg: &str) -> Ran {
        Ran::from(self.output(self.command(CLI), arg).await)
    }

    async fn cli_naming(&self, session: FakeSession, arg: &str) -> Ran {
        Ran::from(self.output(self.naming(session), arg).await)
    }

    fn naming(&self, session: FakeSession) -> Command {
        let mut command = self.command(CLI);
        command.env("XDG_SESSION_ID", session.id);
        command
    }

    async fn output(&self, command: Command, arg: &str) -> Output {
        let mut command = tokio::process::Command::from(command);
        tokio::time::timeout(DEADLINE, command.arg(arg).kill_on_drop(true).output())
            .await
            .expect("the command must not hang")
            .expect("run")
    }

    async fn provider(&self, answer: Answer) -> Provider {
        let ledger = Arc::new(Mutex::new(Ledger {
            answer,
            callers: Vec::new(),
            returned: Vec::new(),
        }));
        let connection = connection::Builder::address(self.address.as_str())
            .serve_at(
                "/org/freedesktop/ScreenSaver",
                StubScreenSaver(Arc::clone(&ledger)),
            )
            .name(SCREENSAVER)
            .build()
            .await
            .expect("stub screensaver");
        Provider { connection, ledger }
    }

    async fn older_daemon(&self) -> Connection {
        connection::Builder::address(self.address.as_str())
            .serve_at(CONTROL_PATH, OlderControl)
            .name(CONTROL)
            .build()
            .await
            .expect("older daemon")
    }

    async fn coverage(&self) -> String {
        let reply = self
            .observer
            .call_method(
                Some(CONTROL),
                CONTROL_PATH,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &(CONTROL, "Coverage"),
            )
            .await
            .expect("Coverage property");
        let value: OwnedVariant = reply.body().deserialize().unwrap();
        value.try_into().expect("Coverage is a string")
    }

    async fn becomes(&self, expected: &str) {
        eventually(expected, || async { self.coverage().await == expected }).await;
    }

    async fn announced(&self, expected: &str) {
        eventually("the Coverage PropertiesChanged", || async {
            self.signals
                .lock()
                .unwrap()
                .coverage
                .last()
                .is_some_and(|last| last == expected)
        })
        .await;
    }

    async fn state_changes(&self, expected: &[bool]) {
        eventually("StateChanged", || async {
            self.signals.lock().unwrap().state_changed.len() >= expected.len()
        })
        .await;
        assert_eq!(self.signals.lock().unwrap().state_changed, expected);
    }

    async fn logind_released(&self) {
        eventually("the logind inhibitor to be released", || async {
            self.held.lock().unwrap().all_released()
        })
        .await;
    }
}

async fn connect(address: &str) -> Connection {
    connection::Builder::address(address)
        .build()
        .await
        .expect("private bus connection")
}

async fn record_signals(observer: &Connection, signals: Arc<Mutex<Signals>>) {
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .path(CONTROL_PATH)
        .build()
        .expect("match rule");
    let mut stream = MessageStream::for_match_rule(rule, observer, None)
        .await
        .expect("signal subscription");
    tokio::spawn(async move {
        while let Some(Ok(message)) = stream.next().await {
            let header = message.header();
            let mut signals = signals.lock().unwrap();
            match header.member().map(|member| member.as_str()) {
                Some("StateChanged") => signals
                    .state_changed
                    .push(message.body().deserialize().unwrap()),
                Some("PropertiesChanged") => {
                    let (_, changed, _): (
                        String,
                        std::collections::HashMap<String, OwnedVariant>,
                        Vec<String>,
                    ) = message.body().deserialize().unwrap();
                    if let Some(value) = changed.get("Coverage") {
                        let value = value.try_clone().unwrap();
                        signals.coverage.push(value.try_into().unwrap());
                    }
                }
                _ => {}
            }
        }
    });
}

struct OlderControl;

#[interface(name = "com.logind.IdleControl")]
impl OlderControl {
    fn enable(&self) -> bool {
        true
    }

    fn disable(&self) -> bool {
        false
    }

    fn toggle(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn enabled(&self) -> bool {
        true
    }
}

#[cfg(feature = "tray")]
mod tray {
    use super::*;

    use std::collections::HashMap;

    const TRAY: &str = env!("CARGO_BIN_EXE_logind-idle-control-tray");

    struct StubWatcher(Arc<Mutex<Option<String>>>);

    #[interface(name = "org.kde.StatusNotifierWatcher")]
    impl StubWatcher {
        fn register_status_notifier_item(
            &self,
            #[zbus(header)] header: Header<'_>,
            _service: String,
        ) {
            *self.0.lock().unwrap() = header.sender().map(ToString::to_string);
        }

        #[zbus(property)]
        fn is_status_notifier_host_registered(&self) -> bool {
            true
        }
    }

    #[derive(Debug, PartialEq)]
    struct Shown {
        icon: String,
        title: String,
        description: String,
        menu: Vec<(String, bool)>,
    }

    fn shown(icon: &str, title: &str, description: &str, menu: &[(&str, bool)]) -> Shown {
        Shown {
            icon: format!("caffeine-cup-{icon}-symbolic"),
            title: title.into(),
            description: description.into(),
            menu: menu
                .iter()
                .map(|(label, enabled)| (label.to_string(), *enabled))
                .collect(),
        }
    }

    fn disabled() -> Shown {
        shown(
            "empty",
            "Idle inhibitor: disabled",
            "System can go idle normally",
            &[("Enable Idle Inhibitor", true)],
        )
    }

    fn full() -> Shown {
        shown(
            "full",
            "Idle inhibitor: ENABLED",
            "System will not go idle",
            &[("Disable Idle Inhibitor", true)],
        )
    }

    fn half() -> Shown {
        shown(
            "full",
            "Idle inhibitor: ENABLED (logind only)",
            NOTE.trim_end(),
            &[
                ("Only the logind inhibitor is held", false),
                ("Disable Idle Inhibitor", true),
            ],
        )
    }

    type Node = (i32, HashMap<String, OwnedVariant>, Vec<OwnedVariant>);
    type ToolTip = (String, Vec<(i32, i32, Vec<u8>)>, String, String);

    struct Tray {
        observer: Connection,
        item: String,
        _process: Process,
        _watcher: Connection,
    }

    impl Tray {
        async fn start(rig: &Rig) -> Self {
            let item = Arc::new(Mutex::new(None));
            let watcher = connection::Builder::address(rig.address.as_str())
                .serve_at("/StatusNotifierWatcher", StubWatcher(Arc::clone(&item)))
                .name("org.kde.StatusNotifierWatcher")
                .build()
                .await
                .expect("stub watcher");
            let process = rig.spawn(TRAY, &[]);
            eventually("the tray to register", || async {
                item.lock().unwrap().is_some()
            })
            .await;
            let item = item.lock().unwrap().clone().unwrap();
            Self {
                observer: rig.observer.clone(),
                item,
                _process: process,
                _watcher: watcher,
            }
        }

        async fn property(&self, name: &str) -> OwnedVariant {
            self.observer
                .call_method(
                    Some(self.item.as_str()),
                    "/StatusNotifierItem",
                    Some("org.freedesktop.DBus.Properties"),
                    "Get",
                    &("org.kde.StatusNotifierItem", name),
                )
                .await
                .expect("tray property")
                .body()
                .deserialize()
                .unwrap()
        }

        async fn menu(&self) -> Vec<(String, bool)> {
            let reply = self
                .observer
                .call_method(
                    Some(self.item.as_str()),
                    "/MenuBar",
                    Some("com.canonical.dbusmenu"),
                    "GetLayout",
                    &(0i32, -1i32, Vec::<String>::new()),
                )
                .await
                .expect("tray menu");
            let (_, (_, _, children)): (u32, Node) = reply.body().deserialize().unwrap();
            children
                .into_iter()
                .map(|child| {
                    let (_, mut properties, _) = Node::try_from(child).expect("menu node");
                    let label = properties.remove("label").expect("label");
                    let enabled = properties
                        .remove("enabled")
                        .is_none_or(|value| bool::try_from(value).unwrap());
                    (String::try_from(label).unwrap(), enabled)
                })
                .collect()
        }

        async fn shown(&self) -> Shown {
            let (_, _, title, description) =
                ToolTip::try_from(self.property("ToolTip").await).expect("tooltip");
            Shown {
                icon: self.property("IconName").await.try_into().unwrap(),
                title,
                description,
                menu: self.menu().await,
            }
        }

        async fn shows(&self, expected: Shown) {
            let deadline = Instant::now() + DEADLINE;
            loop {
                let now = self.shown().await;
                if now == expected {
                    return;
                }
                assert!(Instant::now() < deadline, "tray shows {now:?}");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_tray_follows_coverage_and_the_daemon_coming_and_going() {
        let Some(rig) = Rig::start().await else {
            return;
        };
        let tray = Tray::start(&rig).await;
        tray.shows(disabled()).await;

        std::fs::write(rig.dir.0.join("run/logind-idle-control.state"), "1").expect("state file");
        let daemon = rig.daemon().await;
        tray.shows(half()).await;

        let provider = rig.provider(Answer::Accept).await;
        tray.shows(full()).await;

        provider.connection.close().await.expect("provider exit");
        tray.shows(half()).await;

        rig.cli("disable").await;
        tray.shows(disabled()).await;

        rig.cli("enable").await;
        tray.shows(half()).await;

        drop(daemon);
        tray.shows(disabled()).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_tray_started_after_the_daemon_reads_the_current_coverage() {
        let Some(rig) = Rig::start().await else {
            return;
        };
        let _daemon = rig.daemon().await;
        rig.cli("enable").await;

        let tray = Tray::start(&rig).await;

        tray.shows(half()).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_tray_shows_an_older_daemon_as_plain_enabled() {
        let Some(rig) = Rig::start().await else {
            return;
        };
        let _daemon = rig.older_daemon().await;

        let tray = Tray::start(&rig).await;

        tray.shows(full()).await;
    }
}

struct Ran {
    stdout: String,
    stderr: String,
}

impl From<Output> for Ran {
    fn from(output: Output) -> Self {
        let ran = Self {
            stdout: String::from_utf8(output.stdout).unwrap(),
            stderr: String::from_utf8(output.stderr).unwrap(),
        };
        assert!(output.status.success(), "command failed: {}", ran.stderr);
        ran
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_present_provider_gives_full_coverage_and_disable_hands_both_back() {
    let Some(rig) = Rig::start().await else {
        return;
    };
    let provider = rig.provider(Answer::Accept).await;
    let _daemon = rig.daemon().await;
    assert_eq!(rig.coverage().await, "inactive");

    let enabled = rig.cli("enable").await;
    assert_eq!(enabled.stdout, "Idle inhibitor enabled\n");
    assert_eq!(enabled.stderr, "");
    let status = rig.cli("status").await;
    assert_eq!(status.stdout, "1\n");
    assert_eq!(status.stderr, "");
    assert_eq!(rig.coverage().await, "full");
    rig.announced("full").await;

    let disabled = rig.cli("disable").await;
    assert_eq!(disabled.stdout, "Idle inhibitor disabled\n");
    assert_eq!(rig.coverage().await, "inactive");
    rig.announced("inactive").await;
    eventually("the cookie to come back", || async {
        provider.returned() == [4242]
    })
    .await;
    rig.logind_released().await;

    let toggled = rig.cli("toggle").await;
    assert_eq!(toggled.stdout, "Idle inhibitor toggled\n");
    assert_eq!(toggled.stderr, "");
    assert_eq!(rig.coverage().await, "full");
    rig.state_changes(&[true, false, true]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_provider_gives_logind_only() {
    let Some(rig) = Rig::start().await else {
        return;
    };
    let _daemon = rig.daemon().await;

    let enabled = rig.cli("enable").await;
    assert_eq!(enabled.stdout, format!("Idle inhibitor enabled\n{NOTE}"));
    assert_eq!(enabled.stderr, "");
    assert_eq!(rig.coverage().await, "logind-only");

    let status = rig.cli("status").await;
    assert_eq!(status.stdout, "1\n");
    assert_eq!(status.stderr, NOTE);

    let off = rig.cli("toggle").await;
    assert_eq!(off.stdout, "Idle inhibitor toggled\n");
    assert_eq!(off.stderr, "");
    let on = rig.cli("toggle").await;
    assert_eq!(on.stdout, format!("Idle inhibitor toggled\n{NOTE}"));
}

#[tokio::test(flavor = "multi_thread")]
async fn enabling_again_retries_a_provider_that_refused() {
    let Some(rig) = Rig::start().await else {
        return;
    };
    let provider = rig.provider(Answer::Refuse).await;
    let _daemon = rig.daemon().await;

    rig.cli("enable").await;
    assert_eq!(rig.coverage().await, "logind-only");
    assert_eq!(provider.calls(), 1);

    provider.answer(Answer::Accept);
    rig.cli("enable").await;
    assert_eq!(rig.coverage().await, "full");
    assert_eq!(provider.calls(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_silent_provider_does_not_hang_the_daemon() {
    let Some(rig) = Rig::start().await else {
        return;
    };
    let provider = rig.provider(Answer::Never).await;
    let _daemon = rig.daemon().await;

    rig.cli("enable").await;

    assert_eq!(rig.coverage().await, "logind-only");
    let caller = provider.ledger.lock().unwrap().callers[0].clone();
    eventually("the unanswered connection to close", || async {
        !rig.owned(&caller).await
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_provider_that_starts_later_is_picked_up_without_an_extra_state_change() {
    let Some(rig) = Rig::start().await else {
        return;
    };
    let _daemon = rig.daemon().await;
    rig.cli("enable").await;
    assert_eq!(rig.coverage().await, "logind-only");

    let provider = rig.provider(Answer::Accept).await;

    rig.becomes("full").await;
    rig.announced("full").await;
    assert_eq!(provider.calls(), 1);
    rig.cli("disable").await;
    rig.state_changes(&[true, false]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_provider_that_goes_away_leaves_logind_only_until_another_appears() {
    let Some(rig) = Rig::start().await else {
        return;
    };
    let provider = rig.provider(Answer::Accept).await;
    let _daemon = rig.daemon().await;
    rig.cli("enable").await;
    assert_eq!(rig.coverage().await, "full");

    provider.connection.close().await.expect("provider exit");

    rig.becomes("logind-only").await;
    rig.announced("logind-only").await;
    let replacement = rig.provider(Answer::Accept).await;
    rig.becomes("full").await;
    assert_eq!(replacement.calls(), 1);
    rig.cli("disable").await;
    rig.state_changes(&[true, false]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_name_handed_to_another_provider_moves_the_inhibit_to_it() {
    let Some(rig) = Rig::start().await else {
        return;
    };
    let first = rig.provider(Answer::Accept).await;
    let _daemon = rig.daemon().await;
    rig.cli("enable").await;

    first
        .connection
        .release_name(SCREENSAVER)
        .await
        .expect("release");
    let second = rig.provider(Answer::Accept).await;

    eventually("the new provider to be asked", || async {
        second.calls() == 1
    })
    .await;
    rig.becomes("full").await;
    let abandoned = first.ledger.lock().unwrap().callers[0].clone();
    eventually("the old inhibit connection to close", || async {
        !rig.owned(&abandoned).await
    })
    .await;
    assert_eq!(first.returned(), Vec::<u32>::new());
    assert_eq!(second.returned(), Vec::<u32>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restored_keep_awake_picks_up_a_provider_that_starts_later() {
    let Some(rig) = Rig::start().await else {
        return;
    };
    std::fs::write(rig.dir.0.join("run/logind-idle-control.state"), "1").expect("state file");
    let _daemon = rig.daemon().await;
    assert_eq!(rig.coverage().await, "logind-only");

    let _provider = rig.provider(Answer::Accept).await;

    rig.becomes("full").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn commands_still_succeed_against_a_daemon_without_coverage() {
    let Some(rig) = Rig::start().await else {
        return;
    };
    let _daemon = rig.older_daemon().await;

    for (command, stdout) in [
        ("enable", "Idle inhibitor enabled\n"),
        ("toggle", "Idle inhibitor toggled\n"),
        ("status", "1\n"),
    ] {
        let ran = rig.cli(command).await;
        assert_eq!(ran.stdout, stdout);
        assert_eq!(ran.stderr, UNCHECKED);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn commands_from_a_text_login_reach_the_desktop_daemon() {
    let Some(rig) = Rig::start().await else {
        return;
    };
    let _provider = rig.provider(Answer::Accept).await;
    let _daemon = rig.daemon().await;
    rig.callers_are_in(TEXT_LOGIN);

    rig.cli("enable").await;
    assert_eq!(rig.cli("status").await.stdout, "1\n");
    rig.cli("toggle").await;
    assert_eq!(rig.cli("status").await.stdout, "0\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn commands_from_a_text_login_can_name_the_desktop_session() {
    let Some(rig) = Rig::start().await else {
        return;
    };
    let _provider = rig.provider(Answer::Accept).await;
    let _daemon = rig.daemon().await;
    rig.callers_are_in(TEXT_LOGIN);

    rig.cli_naming(DESKTOP, "enable").await;
    assert_eq!(rig.cli_naming(DESKTOP, "status").await.stdout, "1\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn naming_a_text_session_is_refused() {
    let Some(rig) = Rig::start().await else {
        return;
    };
    let _daemon = rig.daemon().await;

    let output = rig.output(rig.naming(TEXT_LOGIN), "status").await;

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("not a graphical session"), "{stderr}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_daemon_serves_and_stores_the_session_it_is_told() {
    let Some(rig) = Rig::start().await else {
        return;
    };
    rig.callers_are_in(OTHER_DESKTOP);
    let _daemon = Process(
        rig.naming(DESKTOP)
            .arg("daemon")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn"),
    );
    eventually("the daemon to own its name", || rig.owned(CONTROL)).await;

    assert_eq!(rig.coverage().await, "inactive");
    let state = rig.dir.0.join("run/logind-idle-control-session-t1.state");
    assert!(state.exists());
}
