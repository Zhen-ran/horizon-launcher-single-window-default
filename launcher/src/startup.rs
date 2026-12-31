use super::*;

/// The one-window lock (`launcher.lock` in the data folder), held for a desktop launch's
/// life: the operating system frees it when that process ends, however it ends.
enum LauncherLock {
    /// This launch holds it, with this launch's pid recorded beside it.
    Held(std::fs::File),
    /// Another launch holds it. Its pid where it has recorded one yet.
    AlreadyOpen(Option<u32>),
    /// The lock could not be taken or told apart: launch as always rather than refuse
    /// to open over a lock problem.
    Free,
}

/// Takes the lock at `path`, or learns who holds it. Fail-open: any trouble reading or
/// locking the file launches as today, because a stuck launcher is worse than a second
/// window.
fn take_launcher_lock(path: &std::path::Path) -> LauncherLock {
    let Some(parent) = path.parent() else {
        return LauncherLock::Free;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return LauncherLock::Free;
    }
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
    {
        Ok(file) => file,
        Err(_) => return LauncherLock::Free,
    };
    match file.try_lock() {
        Ok(()) => {
            // Who holds it, for a later launch to bring that window forward, in the pid
            // file beside the lock: the lock's own bytes cannot be read by another
            // process while held (Windows locks are mandatory), so a pid written there
            // would be unreadable exactly when a second launch needs it. Written only
            // while held; a reader that finds none yet (the write has not landed) falls
            // back to any window of this launcher. A stale pid from a dead holder is
            // overwritten by the next one.
            let _ = std::fs::write(
                path.with_extension("pid"),
                format!("{}\n", std::process::id()),
            );
            LauncherLock::Held(file)
        }
        Err(std::fs::TryLockError::WouldBlock) => {
            let pid = std::fs::read_to_string(path.with_extension("pid"))
                .ok()
                .and_then(|text| {
                    text.trim()
                        .lines()
                        .next()
                        .and_then(|line| line.trim().parse().ok())
                });
            LauncherLock::AlreadyOpen(pid)
        }
        Err(_) => LauncherLock::Free,
    }
}

/// Parks a thread that takes the lock when its current holder exits, for a launch
/// that opened anyway (`--new-window`, or a restart replacement whose predecessor
/// still holds the lock): the surviving window becomes the holder a later ordinary
/// launch finds and brings forward, instead of opening another. The thread owns
/// the lock file for the process's life.
fn watch_for_launcher_lock(path: std::path::PathBuf) {
    std::thread::spawn(move || loop {
        match take_launcher_lock(&path) {
            LauncherLock::Held(_file) => loop {
                std::thread::sleep(std::time::Duration::from_secs(3600));
            },
            LauncherLock::AlreadyOpen(_) | LauncherLock::Free => {
                std::thread::sleep(std::time::Duration::from_secs(2));
            }
        }
    });
}

/// Brings the open launcher's window forward, for a second launch that found the lock
/// held: Windows points at the holder's window, macOS activates the running app by pid
/// (and says so in a dialog when that fails), other Unix platforms show a desktop
/// notification where one exists. Whether it worked does not change the outcome: the
/// second launch opens nothing either way.
#[cfg(windows)]
fn focus_open_window(holder: Option<u32>) -> bool {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    struct Search {
        holder: Option<u32>,
        found: HWND,
    }

    unsafe fn window_title(hwnd: HWND) -> String {
        let mut buffer = [0u16; 128];
        let length = GetWindowTextW(hwnd, buffer.as_mut_ptr(), buffer.len() as i32);
        if length <= 0 {
            String::new()
        } else {
            String::from_utf16_lossy(&buffer[..length as usize])
        }
    }

    unsafe extern "system" fn find(hwnd: HWND, state: isize) -> i32 {
        let search = &mut *(state as *mut Search);
        if IsWindowVisible(hwnd) == 0 {
            return 1;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        let ours = match search.holder {
            Some(holder) => pid == holder,
            // The holder's pid had not landed in the lock yet: any other launcher's window.
            None => pid != std::process::id(),
        };
        if ours && window_title(hwnd).starts_with("Horizon Launcher") {
            search.found = hwnd;
            return 0;
        }
        1
    }

    let mut search = Search {
        holder,
        found: std::ptr::null_mut(),
    };
    unsafe {
        EnumWindows(Some(find), &mut search as *mut Search as isize);
    }
    if search.found.is_null() {
        return false;
    }
    let hwnd = search.found;
    unsafe {
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        }
        BringWindowToTop(hwnd);
        if SetForegroundWindow(hwnd) != 0 {
            return true;
        }
        // Only the foreground thread may move the foreground, and this launch is not
        // it: borrow its input queue for the attempt, as a launcher activating its
        // open window from a second start does.
        let foreground = GetForegroundWindow();
        let mut foreground_pid = 0u32;
        let foreground_thread = GetWindowThreadProcessId(foreground, &mut foreground_pid);
        let ours = GetCurrentThreadId();
        if foreground_thread != 0
            && foreground_thread != ours
            && AttachThreadInput(ours, foreground_thread, 1) != 0
        {
            BringWindowToTop(hwnd);
            SetForegroundWindow(hwnd);
            AttachThreadInput(ours, foreground_thread, 0);
        }
    }
    true
}

#[cfg(target_os = "macos")]
fn focus_open_window(holder: Option<u32>) -> bool {
    if let Some(pid) = holder {
        let activated = std::process::Command::new("/usr/bin/osascript")
            .args([
                "-e",
                &format!(
                    "tell application \"System Events\" to set frontmost of (first process whose unix id is {pid}) to true"
                ),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        if activated {
            return true;
        }
    }
    let escape = |value: &str| value.replace('\\', "\\\\").replace('"', "\\\"");
    let text = escape(tr("Horizon Launcher is already open."));
    let title = escape(tr("Horizon Launcher"));
    let ok = escape(tr("OK"));
    let _ = std::process::Command::new("/usr/bin/osascript")
        .args([
            "-e",
            &format!(
                "display dialog \"{text}\" with title \"{title}\" buttons {{\"{ok}\"}} default button \"{ok}\""
            ),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    false
}

#[cfg(all(unix, not(target_os = "macos")))]
fn focus_open_window(_holder: Option<u32>) -> bool {
    // No portable way to raise another process's window on Linux, so show the
    // response with whichever desktop tool exists; with none of them the launch
    // still exits on the lock holder's existence alone.
    let title = tr("Horizon Launcher");
    let text = tr("Horizon Launcher is already open.");
    let mut shown = std::process::Command::new("notify-send")
        .arg(&title)
        .arg(&text)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false);
    if !shown {
        shown = std::process::Command::new("zenity")
            .args([
                "--warning",
                &format!("--title={title}"),
                &format!("--text={text}"),
                &format!("--ok-label={}", tr("OK")),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
    }
    if !shown {
        shown = std::process::Command::new("kdialog")
            .arg("--title")
            .arg(&title)
            .arg("--sorry")
            .arg(&text)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
    }
    shown
}

#[cfg(not(any(windows, unix)))]
fn focus_open_window(_holder: Option<u32>) -> bool {
    false
}

/// A launch this process spawned to replace itself (a restart, or the update
/// installer's replacement start): it must open its window even though the
/// process it replaces still holds the lock (that process exits right after
/// spawning it), or a restart could leave no launcher open at all. Read once
/// and scrubbed from the environment, so programs this launch starts later
/// (the game, post-exit commands) do not pose as the restart and bypass the
/// single-instance check.
fn restarted_launch() -> bool {
    let restarted =
        std::env::var_os("HORIZON_LAUNCHER_RESTARTED").is_some_and(|value| value == "1");
    std::env::remove_var("HORIZON_LAUNCHER_RESTARTED");
    restarted
}

// Windows' process-entry stack is only 1 MiB. Keep the entire launcher, including CLI
// dispatch, on an explicitly sized stack instead of constructing startup frames there.
// GPUI initializes OLE, creates windows and pumps their messages on this same thread:
// no COM or GUI state is constructed on the entry thread that waits for it.
// 16 MiB is a generous reserve, sixteen times the 1 MiB default that the startup regression
// test constrains the entry thread to; Windows commits a thread stack only as it grows.
#[cfg(windows)]
pub(super) fn run() {
    let launcher = std::thread::Builder::new()
        .name("launcher".into())
        .stack_size(16 * 1024 * 1024)
        .spawn(run_launcher)
        .unwrap_or_else(|error| {
            eprintln!(
                "{}",
                trf(
                    "Could not start the launcher: {error}",
                    &[("error", &error.to_string())],
                )
            );
            std::process::exit(1);
        });
    if let Err(payload) = launcher.join() {
        std::panic::resume_unwind(payload);
    }
}

// In particular, AppKit must stay on macOS's original main thread.
#[cfg(not(windows))]
pub(super) fn run() {
    run_launcher();
}

/// The bundled faces, which every window of the launcher's sets its text in.
pub(super) fn add_fonts(cx: &mut App) {
    cx.text_system()
        .add_fonts(vec![
            Cow::Borrowed(horizon_theme::fonts::GEIST_MONO),
            Cow::Borrowed(horizon_theme::fonts::BRICOLAGE_REGULAR),
            Cow::Borrowed(horizon_theme::fonts::BRICOLAGE_MEDIUM),
            Cow::Borrowed(horizon_theme::fonts::BRICOLAGE_SEMIBOLD),
            Cow::Borrowed(horizon_theme::fonts::BRICOLAGE_BOLD),
            Cow::Borrowed(horizon_theme::fonts::BRICOLAGE_DISPLAY_BOLD),
            Cow::Borrowed(horizon_theme::fonts::BRICOLAGE_DISPLAY_SEMIBOLD),
            Cow::Borrowed(horizon_theme::fonts::BRICOLAGE_HEADING_SEMIBOLD),
            Cow::Borrowed(horizon_theme::fonts::GEIST_REGULAR),
            Cow::Borrowed(horizon_theme::fonts::GEIST_MEDIUM),
            Cow::Borrowed(horizon_theme::fonts::GEIST_SEMIBOLD),
        ])
        .expect("bundled fonts");
}

/// CLI and MCP start cleanup before their command; a window schedules it on a worker instead.
pub(super) fn cleanup_updates() {
    #[cfg(windows)]
    backend::remove_replaced_binaries();
    backend::cleanup_launcher_updates();
}

/// GPUI draws once inside `open_window`, before the platform presents anything. Let the first
/// platform frame present that scene, then start the worker on the following frame callback.
pub(super) fn after_first_frame(window: &mut Window, work: impl FnOnce() + Send + 'static) {
    window.on_next_frame(move |window, _| {
        window.on_next_frame(move |_, cx| {
            cx.background_spawn(async move { work() }).detach();
        });
    });
}

fn run_launcher() {
    // Before any other thread reads the environment, and before this launch can
    // start children of its own.
    let restarted = restarted_launch();
    horizon_launcher::update_handoff::take_min_restarted_env();
    if let Some(code) = backend::prepare_job::worker() {
        std::process::exit(code);
    }
    horizon_platform::mod_package::holder::retain_capability();
    if let Some(code) = native_mods::internals_rustc_wrapper() {
        std::process::exit(code);
    }
    if let Err(error) = console::attach_for_cli() {
        eprintln!(
            "{}",
            trf(
                "Could not restore the launcher's terminal streams: {error}",
                &[("error", &error.to_string())],
            )
        );
        std::process::exit(1);
    }
    // Windows setup: `setup --quiet` / `uninstall --quiet` run here without a window, and never
    // reach the CLI parser below (so neither the MCP tools nor the completions list them).
    #[cfg(windows)]
    if let Some(code) = horizon_launcher::installer::run_quiet() {
        std::process::exit(code);
    }
    if let Some(worker) = horizon_launcher::relocation::Worker::from_args() {
        let code = if worker.restarts() {
            move_window::run(worker)
        } else {
            worker.run_and_finish(|_| {}, &std::sync::atomic::AtomicBool::new(false))
        };
        std::process::exit(code);
    }
    // A broken location must still open a window: startup() falls back to the default
    // folders and records the error, which Settings shows with Retry and Use the default folder.
    // It keeps the migration lease for the life of the process.
    let _location_error = horizon_launcher::data_location::startup();
    perf::process_started();
    backend::exe_path();
    if let Some(code) = horizon_launcher::update_handoff::run() {
        std::process::exit(code);
    }
    // What the launcher downloads goes through the player's proxy, if they set one: the parts
    // that build their own agents (`horizon-port-pack`) are told before anything starts.
    let settings = horizon_launcher::backend::Settings::load();
    horizon_launcher::proxy::announce(settings.proxy.clone(), settings.custom_cert_path.clone());
    horizon_launcher::i18n::set(settings.language());

    // The setup wizard and `horizon-launcher.exe uninstall` (what Control Panel runs) are windows,
    // not CLI commands: asked of the CLI parser first, `uninstall` was refused as an unknown
    // subcommand, with the error going to the console that Control Panel's start doesn't have.
    #[cfg(windows)]
    let setup_window = horizon_launcher::installer::window_mode();
    #[cfg(not(windows))]
    let setup_window: Option<horizon_launcher::setup_args::Mode> = None;
    let mut _launcher_lock: Option<std::fs::File> = None;
    if setup_window.is_none() {
        if let Some(code) = cli::run() {
            std::process::exit(code);
        }
        // No subcommand, even with global flags: this is a desktop launch. CLI operations
        // opt in separately so reading the log never appends to it.
        horizon_launcher::launcher_log::start();
        horizon_launcher::launcher_log::info("Opening the launcher window");
        horizon_launcher::held_update::finish_started();
        // Single-instance by default: this desktop launch holds launcher.lock in
        // the data folder for its life. An ordinary second launch brings the open
        // window forward and opens nothing. The explicit ways to open another
        // window anyway are --new-window and a replacement launch this process
        // spawned (a restart or an update, marked at the top above), which must
        // open even while its predecessor still holds the lock; those still take
        // the lock when it is free, or watch for it, so the surviving window
        // stays the holder a later launch finds. A benchmark child measures its
        // own window and never joins the gate.
        if !perf::Bench::wanted() {
            let lock_path = backend::data_dir().join("launcher.lock");
            match take_launcher_lock(&lock_path) {
                LauncherLock::Held(file) => _launcher_lock = Some(file),
                LauncherLock::AlreadyOpen(holder) => {
                    if restarted || cli::new_window_requested() {
                        watch_for_launcher_lock(lock_path);
                    } else {
                        focus_open_window(holder);
                        eprintln!("{}", tr("Horizon Launcher is already open."));
                        std::process::exit(0);
                    }
                }
                LauncherLock::Free => {}
            }
        }
    }
    // Steam's Game Mode: a scale for its screen, not the one gamescope's made-up monitor size
    // gives. After the CLI/compiler-wrapper exits above, so those non-GUI invocations never
    // probe X11, and still before GPUI reads the environment.
    crate::gamescope::set_scale();
    // The GPU's texture limit, which caps the pictures made from disk (`picture_cache`).
    horizon_launcher::pictures::probe_gpu_limit();
    gpui_platform::application()
        .with_assets(blocks::Assets)
        // `move`: the closure owns `setup_window`; `run` wants it to outlive this frame.
        .run(move |cx: &mut App| {
            add_fonts(cx);
            cx.bind_keys(key_bindings());
            cx.on_action(|_: &Quit, cx| shut_down(cx));
            // The key press is being handled inside the window, so the window can only be
            // removed once that update has finished.
            cx.on_action(|_: &CloseWindow, cx| {
                cx.defer(|cx| {
                    for window in cx.windows() {
                        let _ = window.update(cx, |_, window, _| window.remove_window());
                    }
                })
            });
            cx.set_menus(menus());
            // The setup exe (and `horizon-launcher.exe uninstall`) opens its own window instead.
            #[cfg(windows)]
            if let Some(mode) = setup_window {
                setup_page::open(mode, cx);
                return;
            }
            #[cfg(not(windows))]
            let _ = setup_window;
            // On a gamescope screen the window fits what its scale leaves (gamescope.rs);
            // elsewhere these are the sizes it always opened at.
            let (window, least) = crate::gamescope::window_sizes();
            let bounds = Bounds::centered(None, size(px(window.0), px(window.1)), cx);
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(size(px(least.0), px(least.1))),
                    titlebar: Some(titlebar::options()),
                    #[cfg(target_os = "linux")]
                    window_decorations: Some(gpui::WindowDecorations::Client),
                    app_id: Some("horizon-launcher".into()),
                    // GPUI draws a window without focus at most every 33 ms to save energy. A
                    // benchmark's window often starts without it (KDE keeps focus from windows
                    // a background process opens), and it measures drawing, not that limit.
                    inactive_frame_interval: if perf::Bench::wanted() {
                        None
                    } else {
                        WindowOptions::default().inactive_frame_interval
                    },
                    ..Default::default()
                },
                |window, cx| cx.new(|cx| crate::window_root::Shell::new(window, cx)),
            )
            .expect("window");
            cx.on_window_closed(|cx, _| shut_down(cx)).detach();
            cx.activate(true);
        });
}

#[cfg(test)]
mod tests {
    use super::after_first_frame;
    use gpui::{AppContext, TestAppContext};

    #[gpui::test]
    fn cleanup_waits_until_after_the_first_platform_frame(cx: &mut TestAppContext) {
        let scratch = tempfile::tempdir().unwrap();
        let retired = scratch.path().join("retired-launcher");
        std::fs::write(&retired, b"old launcher").unwrap();
        let cleanup_target = retired.clone();
        let window = cx.add_window(move |window, _| {
            after_first_frame(window, move || {
                std::fs::remove_file(cleanup_target).unwrap();
            });
            gpui::EmptyView
        });
        cx.run_until_parked();
        assert!(retired.exists(), "opening the window must not run cleanup");

        // Test windows have no platform frame loop; deliver each batch of frame callbacks by hand.
        let next_frame = |cx: &mut TestAppContext| {
            cx.update_window(window.into(), |_, window, cx| {
                window.simulate_next_frame(cx);
            })
            .unwrap();
            cx.run_until_parked();
        };
        next_frame(cx);
        assert!(retired.exists(), "the first frame must precede cleanup");

        next_frame(cx);
        assert!(!retired.exists(), "cleanup must run after the first frame");

        // Later frames must leave newly created files alone: startup cleanup only runs once.
        std::fs::write(&retired, b"keep").unwrap();
        next_frame(cx);
        assert_eq!(std::fs::read(&retired).unwrap(), b"keep");
    }

    /// A second launch is another process, so the holder is one too: this test spawns
    /// itself holding the lock (the `preparer_tree` pattern). It must: on Windows a
    /// second handle in this process takes the lock again (locks are per-process
    /// there), so only a real second process contends, as a real second launch does.
    #[test]
    #[ignore = "daily"]
    fn the_launcher_lock_tells_a_second_launch_who_holds_it() {
        use super::LauncherLock;
        if let Ok(path) = std::env::var("HORIZON_LAUNCHER_LOCK_HOLDER") {
            // The spawned holder: take the lock (recording this process's pid beside
            // it), then hold it until the parent launch kills this process.
            match super::take_launcher_lock(std::path::Path::new(&path)) {
                LauncherLock::Held(_) => {
                    std::thread::sleep(std::time::Duration::from_secs(120));
                }
                _ => panic!("the holder launch takes the lock"),
            }
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("launcher.lock");
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--include-ignored",
                "--exact",
                "startup::tests::the_launcher_lock_tells_a_second_launch_who_holds_it",
                "--nocapture",
            ])
            .env("HORIZON_LAUNCHER_LOCK_HOLDER", &lock)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let holder = child.id();
        // Wait until the holder records its pid beside the lock (it writes only while
        // holding it), so the take below is a genuine second launch, not a race.
        let pid_file = lock.with_extension("pid");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            let recorded = std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|text| text.trim().parse::<u32>().ok());
            if recorded == Some(holder) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "holder never took the lock"
            );
            assert!(
                child.try_wait().unwrap().is_none(),
                "holder exited before taking the lock"
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        match super::take_launcher_lock(&lock) {
            LauncherLock::AlreadyOpen(Some(pid)) => assert_eq!(pid, holder),
            _ => panic!("a second launch learns the holder is open"),
        }
        child.kill().unwrap();
        let _ = child.wait();
        // Free again once the holder process is gone: poll briefly, its exit is async.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            match super::take_launcher_lock(&lock) {
                LauncherLock::Held(_) => break,
                _ => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "lock stayed taken after the holder died"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
            }
        }
    }
}
