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
const SESSION_PATH: &str = "/org/freedesktop/login1/session/t1";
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

struct StubManager(Arc<Mutex<Held>>);

#[interface(name = "org.freedesktop.login1.Manager")]
impl StubManager {
    fn get_session_by_pid(&self, _pid: u32) -> OwnedObjectPath {
        OwnedObjectPath::try_from(SESSION_PATH).unwrap()
    }

    fn inhibit(&self, _what: &str, _who: &str, _why: &str, _mode: &str) -> OwnedFd {
        let (held, peer) = UnixStream::pair().expect("socket pair");
        peer.set_nonblocking(true).expect("nonblocking");
        self.0.lock().unwrap().0.push(peer);
        std::os::fd::OwnedFd::from(held).into()
    }
}

struct StubSession;

#[interface(name = "org.freedesktop.login1.Session")]
impl StubSession {
    #[zbus(property)]
    fn id(&self) -> String {
        "t1".into()
    }

    #[zbus(property, name = "Type")]
    fn session_type(&self) -> String {
        "wayland".into()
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
        let logind = connection::Builder::address(address.as_str())
            .name("org.freedesktop.login1")
            .serve_at("/org/freedesktop/login1", StubManager(Arc::clone(&held)))
            .serve_at(SESSION_PATH, StubSession)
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

    async fn cli(&self, arg: &str) -> Ran {
        let mut command = tokio::process::Command::from(self.command(CLI));
        let output = tokio::time::timeout(DEADLINE, command.arg(arg).kill_on_drop(true).output())
            .await
            .expect("the command must not hang")
            .expect("run");
        Ran::from(output)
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
