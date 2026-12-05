#[path = "../src/bounded_child.rs"]
mod bounded_child;
#[path = "support/mock_portal.rs"]
mod mock_portal;

use std::collections::HashMap;
use std::os::fd::{AsRawFd as _, OwnedFd};
use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc;
use std::time::Duration;

use dbus::arg::{PropMap, Variant};
use eclipse::flatpak::update::{start_newest, update, Outcome, UpdateError};
use eclipse::portal::{
    ExternalUri, IdleInhibit, LauncherChoice, Notice, NoticeId, PortalError, PortalRequest,
    PortalSession, PortalWorker, SteamKeyboard, SteamKeyboardMode,
};
use eclipse::shortcut::{Launcher, PlaceShortcut};
use eclipse::status::Progress;
use mock_portal::{
    Dialog, MockPortal, Replies, TestBus, UpdateReport, FLATPAK_PORTAL, FLATPAK_PORTAL_OBJECT,
    INHIBIT_HANDLE, LAUNCHER_TOKEN, PORTAL_OBJECT, UPDATE_MONITOR,
};

const FLUSH_WAIT: Duration = Duration::from_secs(10);
const PLATFORM_TEST_LIMIT: Duration = Duration::from_secs(300);
const APP_ID: &str = "io.github.kuenec.Eclipse";
const ICON: &[u8] = include_bytes!("fixtures/roblox-api/icon.png");

type SerializedIcon = Variant<(String, Variant<Vec<u8>>)>;

fn answered(replies: Replies) -> (TestBus, MockPortal, PortalSession) {
    let bus = TestBus::start();
    let portal = MockPortal::serve(&bus, replies);
    let session = PortalSession::open(&bus.address()).expect("open the portal session");
    (bus, portal, session)
}

fn answering() -> (TestBus, MockPortal, PortalSession) {
    answered(Replies::Answer { game_mode: 0 })
}

fn notice(id: NoticeId) -> Notice {
    Notice {
        id,
        title: "Title".to_owned(),
        body: "Body".to_owned(),
    }
}

fn pidfd_process(pidfd: &OwnedFd) -> u32 {
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", pidfd.as_raw_fd()))
        .expect("read the received descriptor's fdinfo");
    info.lines()
        .find_map(|line| line.strip_prefix("Pid:"))
        .unwrap_or_else(|| panic!("the received descriptor is not a pidfd:\n{info}"))
        .trim()
        .parse()
        .expect("a pid in the pidfd's fdinfo")
}

fn flushed(worker: &PortalWorker) {
    let (done, acknowledged) = mpsc::sync_channel(1);
    worker
        .submit(PortalRequest::Flush(done))
        .expect("queue the flush");
    acknowledged
        .recv_timeout(FLUSH_WAIT)
        .expect("the worker acknowledges the flush");
}

#[test]
fn open_uri_sends_one_open_uri_call() {
    let (_bus, portal, mut session) = answering();
    let uri = ExternalUri::parse("https://example.org/a?b=c").expect("a web link");

    session
        .handle(PortalRequest::OpenUri(uri))
        .expect("OpenURI succeeds");

    let call = portal.next_call();
    assert_eq!(
        (
            call.path.as_str(),
            call.interface.as_str(),
            call.member.as_str()
        ),
        (PORTAL_OBJECT, "org.freedesktop.portal.OpenURI", "OpenURI")
    );
    assert_eq!(call.signature, "ssa{sv}");
    let (parent, uri, options): (&str, &str, PropMap) = call.message.read3().expect("OpenURI args");
    assert_eq!((parent, uri), ("", "https://example.org/a?b=c"));
    assert!(options.is_empty());
    portal.assert_no_call();
}

#[test]
fn steam_keyboard_requests_open_only_their_steam_uris() {
    let (_bus, portal, mut session) = answering();

    for (keyboard, sent) in [
        (
            SteamKeyboard::Open {
                x: 40,
                y: 620,
                width: 900,
                height: 52,
                mode: SteamKeyboardMode::SingleLine,
            },
            "steam://open/keyboard?XPosition=40&YPosition=620&Width=900&Height=52&Mode=0",
        ),
        (
            SteamKeyboard::Open {
                x: 0,
                y: 360,
                width: 1280,
                height: 300,
                mode: SteamKeyboardMode::MultipleLines,
            },
            "steam://open/keyboard?XPosition=0&YPosition=360&Width=1280&Height=300&Mode=1",
        ),
        (SteamKeyboard::Close, "steam://close/keyboard"),
    ] {
        session
            .handle(PortalRequest::SteamKeyboard(keyboard))
            .expect("OpenURI succeeds");

        let call = portal.next_call();
        assert_eq!(
            (
                call.path.as_str(),
                call.interface.as_str(),
                call.member.as_str()
            ),
            (PORTAL_OBJECT, "org.freedesktop.portal.OpenURI", "OpenURI")
        );
        assert_eq!(call.signature, "ssa{sv}");
        let (parent, uri, options): (&str, &str, PropMap) =
            call.message.read3().expect("OpenURI args");
        assert_eq!((parent, uri), ("", sent));
        assert!(options.is_empty());
    }
    portal.assert_no_call();
}

#[test]
fn register_game_sends_this_process_once() {
    let (_bus, portal, mut session) = answering();

    session
        .handle(PortalRequest::RegisterGame)
        .expect("RegisterGame succeeds");
    session
        .handle(PortalRequest::RegisterGame)
        .expect("a second RegisterGame is a no-op");

    let call = portal.next_call();
    assert_eq!(
        (call.interface.as_str(), call.member.as_str()),
        ("org.freedesktop.portal.GameMode", "RegisterGameByPIDFd")
    );
    assert_eq!(call.signature, "hh");
    let (target, requester): (OwnedFd, OwnedFd) =
        call.message.read2().expect("RegisterGameByPIDFd pidfds");
    assert_eq!(pidfd_process(&target), std::process::id());
    assert_eq!(pidfd_process(&requester), std::process::id());
    portal.assert_no_call();
}

#[test]
fn a_refused_game_registration_is_an_error_and_is_not_retried() {
    let (_bus, portal, mut session) = answered(Replies::Answer { game_mode: -1 });

    let refused = session.handle(PortalRequest::RegisterGame);
    assert!(
        matches!(refused, Err(PortalError::GameModeRejected(-1))),
        "{refused:?}"
    );
    session
        .handle(PortalRequest::RegisterGame)
        .expect("a second RegisterGame is a no-op");

    assert_eq!(portal.next_call().member, "RegisterGameByPIDFd");
    portal.assert_no_call();
}

#[test]
fn a_game_mode_portal_without_gamemoded_is_not_an_error_and_is_not_retried() {
    let (_bus, portal, mut session) = answered(Replies::Answer { game_mode: -2 });

    session
        .handle(PortalRequest::RegisterGame)
        .expect("GameMode being unavailable is not a failure");
    session
        .handle(PortalRequest::RegisterGame)
        .expect("a second RegisterGame is a no-op");

    assert_eq!(portal.next_call().member, "RegisterGameByPIDFd");
    portal.assert_no_call();
}

#[test]
fn idle_inhibit_holds_once_and_closes_the_returned_request_once() {
    let (_bus, portal, mut session) = answering();

    for step in [
        IdleInhibit::Hold,
        IdleInhibit::Hold,
        IdleInhibit::Release,
        IdleInhibit::Release,
    ] {
        session
            .handle(PortalRequest::IdleInhibit(step))
            .expect("the inhibit step succeeds");
    }

    let inhibit = portal.next_call();
    assert_eq!(
        (
            inhibit.path.as_str(),
            inhibit.interface.as_str(),
            inhibit.member.as_str()
        ),
        (PORTAL_OBJECT, "org.freedesktop.portal.Inhibit", "Inhibit")
    );
    assert_eq!(inhibit.signature, "sua{sv}");
    let (window, flags, options): (&str, u32, HashMap<String, Variant<String>>) =
        inhibit.message.read3().expect("Inhibit args");
    assert_eq!((window, flags), ("", 8));
    assert_eq!(
        options,
        HashMap::from([("reason".to_owned(), Variant("Playing Roblox".to_owned()))])
    );
    let close = portal.next_call();
    assert_eq!(
        (
            close.path.as_str(),
            close.interface.as_str(),
            close.member.as_str()
        ),
        (INHIBIT_HANDLE, "org.freedesktop.portal.Request", "Close")
    );
    assert_eq!(close.signature, "");
    portal.assert_no_call();
}

#[test]
fn notices_are_added_and_withdrawn_by_their_wire_id() {
    let (_bus, portal, mut session) = answering();

    for (id, wire_id) in [
        (NoticeId::Client(7), "client-7"),
        (NoticeId::Share, "eclipse-share"),
        (NoticeId::Link, "eclipse-link"),
    ] {
        session
            .handle(PortalRequest::Notify(notice(id)))
            .expect("AddNotification succeeds");
        session
            .handle(PortalRequest::Withdraw(id))
            .expect("RemoveNotification succeeds");

        let add = portal.next_call();
        assert_eq!(
            (add.interface.as_str(), add.member.as_str()),
            ("org.freedesktop.portal.Notification", "AddNotification")
        );
        assert_eq!(add.signature, "sa{sv}");
        let (added, fields): (&str, HashMap<String, Variant<String>>) =
            add.message.read2().expect("AddNotification args");
        assert_eq!(added, wire_id);
        assert_eq!(
            fields,
            HashMap::from([
                ("title".to_owned(), Variant("Title".to_owned())),
                ("body".to_owned(), Variant("Body".to_owned())),
            ])
        );
        let remove = portal.next_call();
        assert_eq!(remove.member, "RemoveNotification");
        assert_eq!(remove.signature, "s");
        let removed: &str = remove.message.read1().expect("RemoveNotification args");
        assert_eq!(removed, wire_id);
    }
    portal.assert_no_call();
}

fn game_shortcut() -> PlaceShortcut {
    let link = "https://www.roblox.com/games/1818/Crossroads";
    PlaceShortcut::for_link(&eclipse::links::parse(link).expect("a game link"))
        .expect("a game link becomes a shortcut")
}

fn assert_launcher_version_asked(portal: &MockPortal) {
    let version = portal.next_call();
    assert_eq!(
        (
            version.path.as_str(),
            version.interface.as_str(),
            version.member.as_str()
        ),
        (PORTAL_OBJECT, "org.freedesktop.DBus.Properties", "Get")
    );
    let asked: (&str, &str) = version.message.read2().expect("Get args");
    assert_eq!(asked, ("org.freedesktop.portal.DynamicLauncher", "version"));
}

fn assert_prepared(portal: &MockPortal, name: &str) {
    let prepare = portal.next_call();
    assert_eq!(
        (
            prepare.path.as_str(),
            prepare.interface.as_str(),
            prepare.member.as_str()
        ),
        (
            PORTAL_OBJECT,
            "org.freedesktop.portal.DynamicLauncher",
            "PrepareInstall"
        )
    );
    assert_eq!(prepare.signature, "ssva{sv}");
    let (parent, sent_name, icon, options): (
        &str,
        &str,
        SerializedIcon,
        HashMap<String, Variant<String>>,
    ) = prepare.message.read4().expect("PrepareInstall args");
    assert_eq!((parent, sent_name), ("", name));
    assert_eq!(icon.0, ("bytes".to_owned(), Variant(ICON.to_vec())));
    assert_eq!(options.keys().collect::<Vec<_>>(), ["handle_token"]);
}

#[test]
fn a_game_shortcut_sends_its_name_and_icon_and_installs_an_entry_that_opens_only_the_place() {
    let (_bus, portal, session) = answered(Replies::Launcher(Dialog::Confirmed));
    let shortcut = game_shortcut();

    let launcher = session
        .dynamic_launcher()
        .expect("the mock offers DynamicLauncher");
    let LauncherChoice::Confirmed(token) = launcher
        .prepare("Crossroads", ICON)
        .expect("PrepareInstall answers")
    else {
        panic!("the mock confirms the dialog");
    };
    assert_eq!(token.name(), "Crossroads");
    launcher
        .install(
            token,
            &shortcut.desktop_file_id(APP_ID),
            &shortcut.desktop_entry(Launcher::Portal),
        )
        .expect("Install succeeds");

    assert_launcher_version_asked(&portal);
    assert_prepared(&portal, "Crossroads");
    let install = portal.next_call();
    assert_eq!(
        (install.interface.as_str(), install.member.as_str()),
        ("org.freedesktop.portal.DynamicLauncher", "Install")
    );
    assert_eq!(install.signature, "sssa{sv}");
    let (sent_token, desktop_file_id, entry, options): (&str, &str, &str, PropMap) =
        install.message.read4().expect("Install args");
    assert_eq!(sent_token, LAUNCHER_TOKEN);
    assert_eq!(
        desktop_file_id,
        "io.github.kuenec.Eclipse.Place1818.desktop"
    );
    let exec: Vec<&str> = entry
        .lines()
        .filter(|line| line.starts_with("Exec="))
        .collect();
    assert_eq!(exec, ["Exec=eclipse open roblox://placeId=1818"]);
    assert!(
        !entry.contains("Name=") && !entry.contains("Icon="),
        "{entry}"
    );
    assert!(options.is_empty());
    portal.assert_no_call();
}

#[test]
fn removing_a_game_shortcut_uninstalls_its_desktop_file_id() {
    let (_bus, portal, session) = answered(Replies::Launcher(Dialog::Confirmed));

    session
        .dynamic_launcher()
        .expect("the mock offers DynamicLauncher")
        .uninstall(&game_shortcut().desktop_file_id(APP_ID))
        .expect("Uninstall succeeds");

    assert_launcher_version_asked(&portal);
    let uninstall = portal.next_call();
    assert_eq!(
        (
            uninstall.path.as_str(),
            uninstall.interface.as_str(),
            uninstall.member.as_str()
        ),
        (
            PORTAL_OBJECT,
            "org.freedesktop.portal.DynamicLauncher",
            "Uninstall"
        )
    );
    assert_eq!(uninstall.signature, "sa{sv}");
    let (desktop_file_id, options): (&str, PropMap) =
        uninstall.message.read2().expect("Uninstall args");
    assert_eq!(
        desktop_file_id,
        "io.github.kuenec.Eclipse.Place1818.desktop"
    );
    assert!(options.is_empty());
    portal.assert_no_call();
}

#[test]
fn a_cancelled_shortcut_dialog_installs_nothing() {
    let (_bus, portal, session) = answered(Replies::Launcher(Dialog::Cancelled));

    let launcher = session
        .dynamic_launcher()
        .expect("the mock offers DynamicLauncher");
    let choice = launcher
        .prepare("Crossroads", ICON)
        .expect("PrepareInstall answers");

    assert!(matches!(choice, LauncherChoice::Cancelled), "{choice:?}");
    assert_launcher_version_asked(&portal);
    assert_prepared(&portal, "Crossroads");
    portal.assert_no_call();
}

#[test]
fn without_the_dynamic_launcher_portal_the_desktop_does_not_offer_shortcuts() {
    let (_bus, portal, session) = answering();
    let bus_alone = TestBus::start();
    let no_portal = PortalSession::open(&bus_alone.address()).expect("open the portal session");

    for session in [&session, &no_portal] {
        let refused = match session.dynamic_launcher() {
            Ok(_) => panic!("DynamicLauncher is not offered"),
            Err(error) => error,
        };
        assert!(
            matches!(refused, PortalError::LauncherUnavailable),
            "{refused:?}"
        );
        assert_eq!(
            refused.to_string(),
            "this desktop does not offer app-menu shortcuts to Flatpak apps: it has no \
             org.freedesktop.portal.DynamicLauncher portal"
        );
    }
    assert_launcher_version_asked(&portal);
    portal.assert_no_call();
}

#[test]
fn without_a_portal_the_error_names_the_call_and_the_bus_error() {
    let bus = TestBus::start();
    let mut session = PortalSession::open(&bus.address()).expect("open the portal session");

    let failed = session
        .handle(PortalRequest::RegisterGame)
        .expect_err("nobody owns the portal name");

    let message = failed.to_string();
    assert!(
        message.contains("org.freedesktop.portal.GameMode.RegisterGameByPIDFd failed"),
        "{message}"
    );
    assert!(
        message.contains("org.freedesktop.DBus.Error.ServiceUnknown"),
        "{message}"
    );
}

#[test]
fn the_worker_handles_requests_in_order_and_acknowledges_a_flush() {
    let bus = TestBus::start();
    let portal = MockPortal::serve(&bus, Replies::Answer { game_mode: 0 });
    let worker = PortalWorker::spawn(Ok(bus.address())).expect("start the worker");

    worker
        .submit(PortalRequest::Notify(notice(NoticeId::Link)))
        .expect("queue the notice");
    worker
        .submit(PortalRequest::Withdraw(NoticeId::Link))
        .expect("queue the withdrawal");
    flushed(&worker);

    assert_eq!(portal.next_call().member, "AddNotification");
    assert_eq!(portal.next_call().member, "RemoveNotification");
    portal.assert_no_call();
}

#[test]
fn a_worker_without_a_bus_still_answers_flushes() {
    let unreachable = eclipse::portal::session_bus_address(
        Some("unix:path=/nonexistent/eclipse-test-bus".as_ref()),
        None,
    )
    .expect("a well-formed address");
    for address in [Err(PortalError::NoSessionBus), Ok(unreachable)] {
        let worker = PortalWorker::spawn(address).expect("start the worker");
        worker
            .submit(PortalRequest::RegisterGame)
            .expect("queue a request");
        flushed(&worker);
    }
}

#[test]
fn the_queue_refuses_the_request_after_32_waiting_ones() {
    let bus = TestBus::start();
    let portal = MockPortal::serve(&bus, Replies::Never);
    let worker = PortalWorker::spawn(Ok(bus.address())).expect("start the worker");
    worker
        .submit(PortalRequest::RegisterGame)
        .expect("queue the request the worker blocks on");
    assert_eq!(portal.next_call().member, "RegisterGameByPIDFd");

    for waiting in 1..=32 {
        worker
            .submit(PortalRequest::Withdraw(NoticeId::Client(waiting)))
            .unwrap_or_else(|error| panic!("request {waiting} should wait in the queue: {error}"));
    }
    let refused = worker.submit(PortalRequest::Withdraw(NoticeId::Client(33)));
    assert!(matches!(refused, Err(PortalError::Busy)), "{refused:?}");
}

struct PlatformTestRoot(PathBuf);

impl PlatformTestRoot {
    fn create(tag: &str) -> Self {
        let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("portal-platform-test-{tag}-{}", std::process::id()));
        std::fs::remove_dir_all(&path).ok();
        std::fs::create_dir_all(path.join("config")).expect("create the config dir");
        Self(path)
    }
}

impl Drop for PlatformTestRoot {
    fn drop(&mut self) {
        let removed = std::fs::remove_dir_all(&self.0);
        if !std::thread::panicking() {
            removed.expect("remove the platform test dir");
        }
    }
}

const NOTHING_NEWER: UpdateReport = UpdateReport {
    status: 1,
    part: None,
    error: None,
};

const fn installing(part: u32, parts: u32, percent: u32) -> UpdateReport {
    UpdateReport {
        status: 0,
        part: Some([part, parts, percent]),
        error: None,
    }
}

fn updated(reports: &'static [UpdateReport]) -> (Result<Outcome, UpdateError>, Vec<Progress>) {
    let bus = TestBus::start();
    let portal = MockPortal::serve(&bus, Replies::Update(reports));
    let mut shown = Vec::new();
    let outcome = update(&bus.address(), |progress| shown.push(progress));
    let created = portal.next_call();
    assert_eq!(
        (
            created.path.as_str(),
            created.interface.as_str(),
            created.member.as_str(),
            created.signature.as_str()
        ),
        (
            FLATPAK_PORTAL_OBJECT,
            FLATPAK_PORTAL,
            "CreateUpdateMonitor",
            "a{sv}"
        )
    );
    let asked = portal.next_call();
    assert!(
        asked
            .path
            .starts_with(&format!("{FLATPAK_PORTAL_OBJECT}/update_monitor/")),
        "{}",
        asked.path
    );
    assert_eq!(
        (
            asked.interface.as_str(),
            asked.member.as_str(),
            asked.signature.as_str()
        ),
        (UPDATE_MONITOR, "Update", "sa{sv}")
    );
    let (parent, options): (&str, PropMap) = asked.message.read2().expect("Update args");
    assert!(parent.is_empty() && options.is_empty());
    portal.assert_no_call();
    (outcome, shown)
}

#[test]
fn an_update_check_that_finds_nothing_newer_installs_nothing() {
    let (outcome, shown) = updated(&[NOTHING_NEWER]);
    assert_eq!(outcome.expect("the check completes"), Outcome::UpToDate);
    assert_eq!(shown, []);
}

#[test]
fn an_update_reports_each_part_until_flatpak_says_it_is_installed() {
    const TWO_PARTS: &[UpdateReport] = &[
        installing(0, 2, 0),
        installing(0, 2, 100),
        installing(1, 2, 40),
        UpdateReport {
            status: 2,
            part: Some([1, 2, 100]),
            error: None,
        },
    ];
    let (outcome, shown) = updated(TWO_PARTS);
    assert_eq!(outcome.expect("the update installs"), Outcome::Updated);
    let part = |part, percent| Progress::Installation {
        part,
        parts: 2,
        percent,
    };
    assert_eq!(shown, [part(0, 0), part(0, 100), part(1, 40)]);
}

#[test]
fn a_refused_update_reports_flatpaks_reason() {
    let (outcome, shown) = updated(&[UpdateReport {
        status: 3,
        part: None,
        error: Some([
            "org.freedesktop.DBus.Error.AccessDenied",
            "Application update not allowed",
        ]),
    }]);
    let error = outcome.expect_err("the update is refused");
    assert_eq!(
        error.to_string(),
        "Application update not allowed (org.freedesktop.DBus.Error.AccessDenied)"
    );
    assert_eq!(shown, []);
}

#[test]
fn an_update_status_flatpak_never_defined_is_an_error() {
    let (outcome, _) = updated(&[UpdateReport {
        status: 9,
        part: None,
        error: None,
    }]);
    assert!(
        matches!(outcome, Err(UpdateError::UnknownStatus(Some(9)))),
        "{outcome:?}"
    );
}

#[test]
fn without_the_flatpak_portal_the_update_names_the_call_that_failed() {
    let bus = TestBus::start();
    let error = update(&bus.address(), |_| {}).expect_err("no portal answers");
    let text = error.to_string();
    assert!(
        text.starts_with("org.freedesktop.portal.Flatpak.CreateUpdateMonitor failed: "),
        "{text}"
    );
}

#[test]
fn the_updated_eclipse_starts_as_the_newest_version_with_the_same_launch() {
    let bus = TestBus::start();
    let portal = MockPortal::serve(&bus, Replies::Update(&[]));
    let mut eclipse = Command::new("/app/bin/eclipse");
    eclipse
        .arg("__launch-link")
        .env("ECLIPSE_LAUNCH_LINK", "roblox://placeId=1818")
        .env("ECLIPSE_STARTED_BY_UPDATE", "1");

    start_newest(&bus.address(), &eclipse).expect("Spawn succeeds");

    let call = portal.next_call();
    assert_eq!(
        (
            call.path.as_str(),
            call.interface.as_str(),
            call.member.as_str()
        ),
        (FLATPAK_PORTAL_OBJECT, FLATPAK_PORTAL, "Spawn")
    );
    assert_eq!(call.signature, "ayaaya{uh}a{ss}ua{sv}");
    type Spawn = (
        Vec<u8>,
        Vec<Vec<u8>>,
        HashMap<u32, OwnedFd>,
        HashMap<String, String>,
        u32,
        PropMap,
    );
    let (directory, argv, streams, environment, flags, options): Spawn =
        call.message.read_all().expect("Spawn args");
    assert_eq!(directory, b"\0");
    assert_eq!(
        argv,
        [b"/app/bin/eclipse\0".to_vec(), b"__launch-link\0".to_vec()]
    );
    let mut passed: Vec<u32> = streams.keys().copied().collect();
    passed.sort_unstable();
    assert_eq!(passed, [0, 1, 2]);
    assert_eq!(
        environment,
        HashMap::from([
            (
                "ECLIPSE_LAUNCH_LINK".to_owned(),
                "roblox://placeId=1818".to_owned()
            ),
            ("ECLIPSE_STARTED_BY_UPDATE".to_owned(), "1".to_owned()),
        ])
    );
    assert_eq!(flags, 2, "only FLATPAK_SPAWN_FLAGS_LATEST_VERSION is set");
    assert!(options.is_empty());
    portal.assert_no_call();
}

fn platform_test_can_boot() -> bool {
    let apk = eclipse::apk::ApkSetPaths::from_env()
        .expect("ECLIPSE_ROBLOX_APK must name an APK or a directory holding base.apk")
        .is_some();
    if !apk {
        eprintln!(
            "SKIP: Roblox APK absent (set ECLIPSE_ROBLOX_APK to an APK file or to a directory \
             holding base.apk and {})",
            eclipse::abi::Abi::HOST.split_apk()
        );
        return false;
    }
    let runtime = eclipse::runtime::find_libart().is_ok()
        && eclipse::runtime::find_framework().is_ok()
        && eclipse::runtime::find_boot_image().is_ok();
    if !runtime {
        eprintln!(
            "SKIP: Android runtime absent (ART, its boot image or the patched framework; set \
             ECLIPSE_LIBART and ECLIPSE_ANDROID_FRAMEWORK_DIR)"
        );
        return false;
    }
    true
}

fn assert_added_notice(call: &mock_portal::PortalCall, [id, title, body]: [&str; 3], text: &str) {
    assert_eq!(
        (call.interface.as_str(), call.member.as_str()),
        ("org.freedesktop.portal.Notification", "AddNotification"),
        "{text}"
    );
    let (added, fields): (&str, HashMap<String, Variant<String>>) =
        call.message.read2().expect("AddNotification args");
    assert_eq!(added, id, "{text}");
    assert_eq!(
        fields,
        HashMap::from([
            ("title".to_owned(), Variant(title.to_owned())),
            ("body".to_owned(), Variant(body.to_owned())),
        ]),
        "{text}"
    );
}

#[test]
fn platform_test_sends_client_notifications_links_and_shares_to_the_portal() {
    if !platform_test_can_boot() {
        return;
    }
    let bus = TestBus::start();
    let portal = MockPortal::serve(&bus, Replies::Answer { game_mode: 0 });
    let root = PlatformTestRoot::create("notifications");

    let out = bounded_child::output(
        Command::new(env!("CARGO_BIN_EXE_eclipse"))
            .arg("__platform-test")
            .env("DBUS_SESSION_BUS_ADDRESS", bus.address().as_str())
            .env("XDG_CONFIG_HOME", root.0.join("config"))
            .env("ECLIPSE_APP_DATA_DIR", root.0.join("app-data")),
        PLATFORM_TEST_LIMIT,
    );
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    assert!(
        out.status.success(),
        "__platform-test exited non-zero ({:?}).\n{text}",
        out.status.code()
    );
    for line in [
        "NotificationManager natives returned without an exception; nativeInitBuilder returned 0",
        "Activity.nativeOpenURI(\"https://example.org/x\") returned",
        "Activity.nativeOpenURI(\"roblox://placeId=1\") threw \
         android.content.ActivityNotFoundException",
        "Context.nativeShareFile(\"hi https://www.roblox.com/share?code=X\", -1) returned",
        "host clipboard slot holds \"hi https://www.roblox.com/share?code=X\"",
    ] {
        assert!(
            text.lines()
                .any(|output| output.strip_prefix("__platform-test: ") == Some(line)),
            "missing {line:?}.\n{text}"
        );
    }

    assert_added_notice(&portal.next_call(), ["client-7", "Title", "Body"], &text);
    let remove = portal.next_call();
    assert_eq!(
        (remove.interface.as_str(), remove.member.as_str()),
        ("org.freedesktop.portal.Notification", "RemoveNotification"),
        "{text}"
    );
    let removed: &str = remove.message.read1().expect("RemoveNotification args");
    assert_eq!(removed, "client-7");

    let open = portal.next_call();
    assert_eq!(
        (open.interface.as_str(), open.member.as_str()),
        ("org.freedesktop.portal.OpenURI", "OpenURI"),
        "{text}"
    );
    let (parent, uri, options): (&str, &str, PropMap) = open.message.read3().expect("OpenURI args");
    assert_eq!((parent, uri), ("", "https://example.org/x"));
    assert!(options.is_empty());
    assert_added_notice(
        &portal.next_call(),
        [
            "eclipse-link",
            "Can't open this link",
            "Eclipse opens web and email links only.",
        ],
        &text,
    );
    assert_added_notice(
        &portal.next_call(),
        [
            "eclipse-share",
            "Copied to clipboard",
            "Paste it wherever you want to share it.",
        ],
        &text,
    );
    portal.assert_no_call();
}
