//! One game run: build the runtime, write the loader's files, start the
//! game (on Linux in gamescope with the library read-only), feed its input,
//! wait, and leave nothing behind.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use initiald_core::catalog::{Game, Route};
use initiald_core::input::StickLayout;
use initiald_core::launch::{self, Places, Plan};
use initiald_core::runtime;
use initiald_core::saves;
use initiald_core::settings::Settings;
use rea_launcher::catalog::{Host, Support};
use rea_launcher::gamescope::CommandLine;
use rea_launcher::hub::{HubConfig, HubPaths};
use rea_launcher::library::Entry;
use rea_launcher::linkfarm::{self, Occupied, Op};
use rea_launcher::wheel::Script;
use rea_launcher::{fsx, session, wal};
use rea_launcher_native::child;
use rea_launcher_native::feeder::{self, Feeding, Scripted, Tuning};
use rea_launcher_native::group::{Group, Tag};
use rea_launcher_native::supervise::{self, Ended, Hold, Options, Outcome, Watcher};

use crate::input::Wal;
use crate::paths::Folders;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Display {
    Screen,
    /// In a headless gamescope (tests, screenshots).
    Headless,
}

pub struct Prepared {
    pub game: Game,
    pub plan: Plan,
    pub route: Route,
    /// The library folders, bound read-only around the game on Linux.
    pub libraries: Vec<PathBuf>,
    /// The launcher's data folder (runtimes, windowsarcadeloader's prefix),
    /// bound writable after the libraries (a library may hold it).
    pub writable: Vec<PathBuf>,
    pub runtime: PathBuf,
    pub wal_root: PathBuf,
    /// Bundled Linux helper binaries (`components/bin`, e.g. `cabextract`).
    pub components_bin: PathBuf,
    /// Per-game card and progress saves folder (`<data>/saves/<slug>`).
    pub saves_dir: PathBuf,
    /// [`Game::first_start_marker`] in the runtime, when the game has one.
    pub first_start: Option<PathBuf>,
}

/// What drives the game.
pub enum Feed {
    /// The input thread (pads and wheels through SDL).
    Devices {
        tx: Sender<feeder::Command>,
        deadzone: f32,
    },
    /// A timed script (tests).
    Script(Script),
    /// Nothing: windowsarcadeloader's input is held open until the stop
    /// (a closed input tells it to quit at once). The native loaders read
    /// SDL themselves.
    None,
}

impl Feed {
    /// One start's feed of a loader that reads `layout`'s stick lines.
    fn start(&self, layout: Option<StickLayout>) -> Box<dyn supervise::Feed> {
        match (self, layout) {
            (Feed::Devices { tx, deadzone }, Some(l)) => Box::new(Feeding::new(
                tx.clone(),
                Box::new(Wal(l)),
                Tuning {
                    deadzone: *deadzone,
                    ..Tuning::default()
                },
            )),
            (Feed::Script(script), Some(l)) => {
                Box::new(Scripted::new(Box::new(Wal(l)), script.clone()))
            }
            _ => Box::new(Hold::default()),
        }
    }
}

fn check_components(game: &Game, p: &HubPaths) -> Result<()> {
    let c = p.components();
    let windows = Host::current() == Host::Windows;
    let need: Vec<PathBuf> = match game.route {
        Route::Lindbergh => vec![
            c.lindbergh.join("lindbergh"),
            c.lindbergh.join("lindbergh.so"),
        ],
        Route::Wal { .. } if windows => vec![
            c.wal.join("arcade-launcher.exe"),
            c.wal.join("payloads"),
            c.wal.join("systemprofiles"),
        ],
        Route::Wal { .. } => vec![
            c.wal.join("arcade-launcher"),
            c.wal.join("payloads"),
            c.wal.join("systemprofiles"),
            c.runner.join("bin/wine"),
        ],
        Route::Flycast { .. } if windows => vec![c.flycast.join("flycast.exe")],
        Route::Flycast { .. } => vec![],
    };
    let missing: Vec<String> = need
        .iter()
        .filter(|f| !f.exists())
        .map(|f| f.display().to_string())
        .collect();
    if !missing.is_empty() {
        bail!(
            "{} needs launcher components that are missing:\n  {}\n(see README, \"Components\")",
            game.title,
            missing.join("\n  ")
        );
    }
    if !windows && matches!(game.route, Route::Flycast { .. }) && which("flycast").is_none() {
        bail!("{} runs in Flycast, which is not installed", game.title);
    }
    if windows && needs_vc2008(game, &windows_dir()) {
        bail!(
            "{} needs Microsoft's Visual C++ 2008 runtime, which this PC doesn't have yet. \
             Install it, then try again: {VC2008_X86_URL}",
            game.title
        );
    }
    if windows && needs_xaudio23(game, &windows_dir()) {
        bail!(
            "{} needs Microsoft's DirectX End-User Runtime (June 2010) for its sound \
             (XAudio2 2.3), which this PC doesn't have yet. Install it, then try again: \
             {DIRECTX_JUN2010_URL}",
            game.title
        );
    }
    Ok(())
}

/// Microsoft's Visual C++ 2008 SP1 Redistributable (x86), where Microsoft
/// publishes it.
const VC2008_X86_URL: &str = "https://download.microsoft.com/download/5/D/8/5D8C65CB-C849-4025-8E95-C3966CAFD8AE/vcredist_x86.exe";

/// Microsoft's DirectX End-User Runtime (June 2010), where Microsoft
/// publishes it.
const DIRECTX_JUN2010_URL: &str = "https://download.microsoft.com/download/8/4/A/84A35BF1-DAFE-4AE8-82AF-AD2AE20B6B14/directx_Jun2010_redist.exe";

/// The Windows folder (`%SystemRoot%`).
fn windows_dir() -> PathBuf {
    std::env::var_os("SystemRoot").map_or(PathBuf::from(r"C:\Windows"), PathBuf::from)
}

/// Whether `game` needs Microsoft's Visual C++ 2008 SP1 runtime (x86) and the
/// Windows folder `windir` lacks it. The RingEdge games' programs (Initial D
/// 6, 7, 8) load it through their manifest (`Microsoft.VC90.CRT`
/// 9.0.30729); Windows doesn't include it and the dumps don't carry it, and
/// without it Windows refuses to start the program, with no window and no
/// message. Any 9.0.30729 build in the side-by-side store does: Windows
/// redirects the games' 9.0.30729.4148 to the newest one installed.
fn needs_vc2008(game: &Game, windir: &Path) -> bool {
    ringedge(game)
        && !fs::read_dir(windir.join("WinSxS")).is_ok_and(|dir| {
            dir.flatten().any(|e| {
                e.file_name()
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .starts_with("x86_microsoft.vc90.crt_1fc8b3b9a1e18e3b_9.0.30729.")
            })
        })
}

/// Whether `game` runs on the RingEdge payload (Initial D 6, 7, 8).
fn ringedge(game: &Game) -> bool {
    matches!(
        game.route,
        Route::Wal {
            system: "ringedge",
            ..
        }
    )
}

/// Whether `game` needs XAudio2 2.3 and the Windows folder `windir` lacks
/// it. The RingEdge games create their sound engine through COM (XAudio2
/// 2.3's class, from the DirectX SDK of November 2008); Windows 10 and 11
/// don't include it, only Microsoft's DirectX End-User Runtime (June 2010)
/// installs it. Without it the game reads a null pointer a few seconds after
/// its start and closes (0xc0000005). The games are 32-bit: the DLL lives in
/// `SysWOW64` on the 64-bit Windows the package is for.
fn needs_xaudio23(game: &Game, windir: &Path) -> bool {
    ringedge(game) && !windir.join("SysWOW64").join("xaudio2_3.dll").is_file()
}

/// What a game's first start sets up on this computer before the game runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Setup {
    /// lindbergh-loader, built (Initial D 4 and 5; its licence forbids
    /// shipping it).
    Lindbergh,
    /// Microsoft's Visual C++ 2008 runtime, installed from the package's
    /// `components/vcredist/` (Initial D 6, 7 and 8 on Windows).
    VisualCpp2008,
    /// XAudio2 2.3, installed by Microsoft's DirectX setup from the package's
    /// `components/directx/` (Initial D 6, 7 and 8 on Windows).
    DirectX,
}

/// What `game` needs set up before it can start, in order (nothing for a
/// game that can't start here: its refusal comes first).
pub fn setup_needed(paths: &HubPaths, game: &Game) -> Vec<Setup> {
    if let Support::Blocked(_) = game.support_on(Host::current()) {
        return Vec::new();
    }
    if needs_lindbergh_build(paths, game) {
        return vec![Setup::Lindbergh];
    }
    if Host::current() == Host::Windows {
        windows_setup_needed(paths, game, &windows_dir())
    } else {
        Vec::new()
    }
}

/// The Microsoft runtimes `game` needs on Windows (folder `windir`) whose
/// installers the package carries.
fn windows_setup_needed(paths: &HubPaths, game: &Game, windir: &Path) -> Vec<Setup> {
    let mut setups = Vec::new();
    if needs_vc2008(game, windir) && paths.vcredist().is_file() {
        setups.push(Setup::VisualCpp2008);
    }
    if needs_xaudio23(game, windir) && paths.directx_setup().is_file() {
        setups.push(Setup::DirectX);
    }
    setups
}

/// Sets `setup` up; `stop` ends the wait (the caller checks it after).
pub fn set_up(paths: &HubPaths, setup: Setup, stop: &AtomicBool) -> Result<()> {
    match setup {
        Setup::Lindbergh => build_lindbergh(paths, stop),
        Setup::VisualCpp2008 => {
            let code = install_elevated(&paths.vcredist(), "/qb", "Visual C++ 2008", stop)?;
            if code != 0 {
                bail!("Microsoft's Visual C++ 2008 installer ended with code {code}");
            }
            Ok(())
        }
        Setup::DirectX => {
            // DXSETUP: 0 done; anything else failed (it logs to
            // %windir%\Logs\DirectX.log)
            let code = install_elevated(&paths.directx_setup(), "/silent", "DirectX", stop)?;
            if code != 0 {
                bail!(
                    "Microsoft's DirectX setup ended with code {code} \
                     (its log: %windir%\\Logs\\DirectX.log)"
                );
            }
            Ok(())
        }
    }
}

/// How often a setup's wait looks at the stop flag.
const SETUP_POLL: Duration = Duration::from_millis(200);

/// Runs Microsoft's installer `installer` with `params` as administrator
/// (Windows asks the player first) and waits for it, or until `stop` (the
/// installer, elevated, is left to the player). `what` names the runtime in
/// errors. Its exit code; Visual C++'s codes 0 and 3010 (installed, a
/// restart asked for, which the games don't need) are both success.
#[cfg(windows)]
fn install_elevated(installer: &Path, params: &str, what: &str, stop: &AtomicBool) -> Result<u32> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_CANCELLED};
    use windows_sys::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx,
    };
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
    use windows_sys::Win32::UI::Shell::{
        SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
    };
    let wide = |s: &std::ffi::OsStr| s.encode_wide().chain([0]).collect::<Vec<u16>>();
    let (verb, file, params) = (
        wide("runas".as_ref()),
        wide(installer.as_os_str()),
        wide(params.as_ref()),
    );
    // COM on this thread, as ShellExecuteEx asks (the hub calls from its
    // session thread); already set up is fine too
    unsafe {
        CoInitializeEx(
            std::ptr::null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        )
    };
    // SAFETY: the strings outlive the call; the process handle is closed below
    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.lpParameters = params.as_ptr();
    info.nShow = 1; // SW_SHOWNORMAL
    if unsafe { ShellExecuteExW(&mut info) } == 0 {
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() == Some(ERROR_CANCELLED as i32) {
            bail!("the {what} runtime wasn't installed: Windows' permission was refused");
        }
        return Err(e).with_context(|| format!("starting {}", installer.display()));
    }
    if info.hProcess.is_null() {
        // started without a handle to wait on: the check that follows decides
        return Ok(0);
    }
    let mut code = 0u32;
    // SAFETY: the handle ShellExecuteEx gave, closed once
    unsafe {
        while WaitForSingleObject(info.hProcess, SETUP_POLL.as_millis() as u32) == WAIT_TIMEOUT {
            if stop.load(Ordering::SeqCst) {
                CloseHandle(info.hProcess);
                bail!("stopped while Microsoft's {what} installer ran");
            }
        }
        GetExitCodeProcess(info.hProcess, &mut code);
        CloseHandle(info.hProcess);
    }
    // 3010: installed, a restart is asked for (the games don't need one)
    if code == 3010 { Ok(0) } else { Ok(code) }
}

#[cfg(not(windows))]
fn install_elevated(
    _installer: &Path,
    _params: &str,
    what: &str,
    _stop: &AtomicBool,
) -> Result<u32> {
    bail!("Microsoft's {what} installer is a Windows program")
}

/// windowsarcadeloader's own port.
const DEFAULT_WAL_PORT: u16 = 33700;
/// ALLS and Sega Nu service offsets above `WAL_PORT` (ALL.Net +102 through
/// Zero's five UDP echo ports +108..=+112).
const WAL_SERVICE_OFFSETS: std::ops::RangeInclusive<u16> = 102..=112;

fn free_wal_port(from: u16) -> u16 {
    free_wal_port_with(
        from,
        |p| std::net::TcpListener::bind(("127.0.0.1", p)).is_ok(),
        |p| std::net::UdpSocket::bind(("127.0.0.1", p)).is_ok(),
    )
}

fn free_wal_port_with(
    from: u16,
    tcp_free: impl Fn(u16) -> bool,
    udp_free: impl Fn(u16) -> bool,
) -> u16 {
    let both = |p: u16| tcp_free(p) && udp_free(p);
    wal::free_port_block_with(from, |p| {
        if !both(p) {
            return false;
        }
        // When `free_port_block_with` probes the base port (`p == from + 200*k`),
        // also check +111 and +112 (Zero's 4th and 5th UDP echo sockets).
        if p >= from && (p - from).is_multiple_of(200) {
            WAL_SERVICE_OFFSETS
                .clone()
                .all(|o| p.checked_add(o).is_some_and(both))
        } else {
            true
        }
    })
}

/// Appends fresh payload (`wal-<system>.log`) and `amdaemon.log` tails from a
/// `Route::Wal` run into `session.log` so bug reports carry daemon and payload
/// errors automatically (#21).
fn append_wal_logs(
    out: &mut dyn std::io::Write,
    route: Route,
    wal_root: &Path,
    runtime: &Path,
    since: std::time::SystemTime,
) {
    let Route::Wal { system, profile } = route else {
        return;
    };
    let floor = since
        .checked_sub(Duration::from_secs(2))
        .unwrap_or(std::time::UNIX_EPOCH);
    let run_dir = wal_root.join("run").join(system).join(profile);
    let mut candidates = vec![
        (
            format!("wal-{system}.log"),
            run_dir.join(format!("wal-{system}.log")),
        ),
        (
            "amdaemon.log".to_string(),
            runtime.join("AppData/amdaemon.log"),
        ),
        ("amdaemon.log".to_string(), run_dir.join("amdaemon.log")),
    ];
    // Zero Ver. 2's profile sits under `systemprofiles/seganu/` yet sets
    // `system: alls`, so windowsarcadeloader writes `run/alls/<profile>/wal-alls.log`.
    if system != "alls" {
        let alls_dir = wal_root.join("run/alls").join(profile);
        candidates.push(("wal-alls.log".to_string(), alls_dir.join("wal-alls.log")));
        candidates.push(("amdaemon.log".to_string(), alls_dir.join("amdaemon.log")));
    }
    let mut seen = Vec::new();
    for (label, path) in candidates {
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if meta.len() == 0 || meta.modified().is_ok_and(|m| m < floor) {
            continue;
        }
        let canon = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if seen.contains(&canon) {
            continue;
        }
        seen.push(canon);
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        if lines.is_empty() {
            continue;
        }
        const HEAD: usize = 35;
        const TAIL: usize = 65;
        let _ = writeln!(out, "# --- {label} ---");
        if lines.len() <= HEAD + TAIL {
            for line in &lines {
                let _ = writeln!(out, "{line}");
            }
        } else {
            for line in &lines[..HEAD] {
                let _ = writeln!(out, "{line}");
            }
            let omitted = lines.len() - HEAD - TAIL;
            let _ = writeln!(out, "# ... ({omitted} lines omitted) ...");
            for line in &lines[lines.len() - TAIL..] {
                let _ = writeln!(out, "{line}");
            }
        }
    }
}

/// Returns the plain target path when a `QueryDosDeviceW` entry is a leftover `DefineDosDevice`
/// mapping pointing inside `data_dir` (`#22`).
#[cfg_attr(not(windows), allow(dead_code))]
fn stale_subst_target<'a>(entry: &'a str, data_dir: &Path) -> Option<&'a str> {
    let path = entry.strip_prefix(r"\??\")?;
    let raw_base = data_dir.to_string_lossy();
    let base = raw_base
        .strip_prefix(r"\\?\")
        .unwrap_or(&raw_base)
        .replace('/', r"\")
        .trim_end_matches('\\')
        .to_ascii_lowercase();
    if base.is_empty() {
        return None;
    }
    let norm = path.replace('/', r"\").to_ascii_lowercase();
    let matches = norm == base
        || (norm.starts_with(&base) && norm.as_bytes().get(base.len()) == Some(&b'\\'));
    matches.then_some(path)
}

/// Removes any leftover `DefineDosDevice` mappings pointing inside `data_dir` across `A:`..`Z:`
/// (`#22`).
#[cfg(windows)]
pub fn cleanup_stale_subst_drives(data_dir: &Path) {
    use windows_sys::Win32::Storage::FileSystem::{
        DDD_EXACT_MATCH_ON_REMOVE, DDD_RAW_TARGET_PATH, DDD_REMOVE_DEFINITION, DefineDosDeviceW,
        QueryDosDeviceW,
    };
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let mut buf = vec![0u16; 8192];
    for b in b'A'..=b'Z' {
        if matches!(b, b'C' | b'Z') {
            continue;
        }
        let device = format!("{}:", b as char);
        let dev_w = wide(&device);
        let n =
            unsafe { QueryDosDeviceW(dev_w.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) } as usize;
        if n == 0 {
            continue;
        }
        for slice in buf[..n.min(buf.len())].split(|&c| c == 0) {
            if slice.is_empty() {
                continue;
            }
            let entry = String::from_utf16_lossy(slice);
            if let Some(target) = stale_subst_target(&entry, data_dir) {
                let removed = unsafe {
                    DefineDosDeviceW(
                        DDD_REMOVE_DEFINITION | DDD_EXACT_MATCH_ON_REMOVE,
                        dev_w.as_ptr(),
                        wide(target).as_ptr(),
                    ) != 0
                        || DefineDosDeviceW(
                            DDD_RAW_TARGET_PATH | DDD_REMOVE_DEFINITION | DDD_EXACT_MATCH_ON_REMOVE,
                            dev_w.as_ptr(),
                            wide(&entry).as_ptr(),
                        ) != 0
                };
                let _ = removed;
            }
        }
    }
}

#[cfg(not(windows))]
pub fn cleanup_stale_subst_drives(_data_dir: &Path) {}

/// True for a symbolic link or (on Windows) an NTFS directory junction / reparse point.
fn is_link(m: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const REPARSE_POINT: u32 = 0x400;
        m.file_type().is_symlink() || m.file_attributes() & REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        m.file_type().is_symlink()
    }
}

/// Clears read-only attributes on regular files copied into `root` without
/// ever following symlinks or junctions into the player's dump folder (#21).
fn clear_readonly_tree(root: &Path) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if is_link(&meta) {
            continue;
        }
        if meta.is_dir() {
            clear_readonly_tree(&path);
        } else if meta.is_file() {
            let mut perms = meta.permissions();
            if perms.readonly() {
                #[allow(clippy::permissions_set_readonly_false)]
                perms.set_readonly(false);
                let _ = fs::set_permissions(&path, perms);
            }
        }
    }
}

/// Whether `game` needs lindbergh-loader built first (its first start on
/// this computer).
fn needs_lindbergh_build(paths: &HubPaths, game: &Game) -> bool {
    game.route == Route::Lindbergh && !paths.lindbergh().join("lindbergh.so").is_file()
}

/// Builds lindbergh-loader into the data folder with
/// `scripts/build-components.sh` (git and docker or podman, a few minutes);
/// its output goes to `lindbergh-build.log` there. The script dies with the
/// launcher and is ended on `stop`.
fn build_lindbergh(paths: &HubPaths, stop: &AtomicBool) -> Result<()> {
    let script = paths.build_script();
    if !script.is_file() {
        bail!("the build script is missing ({})", script.display());
    }
    if which("git").is_none() {
        bail!("building lindbergh-loader needs git, which is not installed");
    }
    // the engine the script picks: docker, else podman
    let Some(engine) = which("docker").or_else(|| which("podman")) else {
        bail!("building lindbergh-loader needs docker or podman, and neither is installed");
    };
    let container = build_container();
    let target = paths.lindbergh_build_target();
    fs::create_dir_all(&target).with_context(|| format!("creating {}", target.display()))?;
    let log_path = paths.data.join("lindbergh-build.log");
    let log =
        fs::File::create(&log_path).with_context(|| format!("creating {}", log_path.display()))?;
    let mut build = child::spawn_tied(
        build_command(&script, &target, &container)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log),
    )
    .context("starting the build script")?;
    let status = loop {
        if let Some(status) = build.try_wait()? {
            break status;
        }
        if stop.load(Ordering::SeqCst) {
            // the container outlives the script: stop it by its name
            let _ = stop_container(&engine, &container)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let _ = build.kill();
            let _ = build.wait();
            bail!("stopped while lindbergh-loader was being built");
        }
        std::thread::sleep(SETUP_POLL);
    };
    if !status.success() || !paths.lindbergh().join("lindbergh.so").is_file() {
        bail!(
            "building lindbergh-loader failed ({status}); its output is in {}",
            log_path.display()
        );
    }
    Ok(())
}

/// The lindbergh-loader build container's name: this launcher's own, so a
/// Stop ends that container and nothing else.
fn build_container() -> String {
    format!("rea-initiald-build-{}", std::process::id())
}

/// `scripts/build-components.sh <target> lindbergh`, its container named
/// `container`.
fn build_command(script: &Path, target: &Path, container: &str) -> Command {
    let mut cmd = Command::new("sh");
    cmd.arg(script)
        .arg(target)
        .arg("lindbergh")
        .env("REA_BUILD_NAME", container);
    cmd
}

/// Stops the container `container` with `engine` (docker or podman).
fn stop_container(engine: &Path, container: &str) -> Command {
    let mut cmd = Command::new(engine);
    cmd.args(["stop", "--time", "2", container]);
    cmd
}

fn which(program: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|d| d.join(program))
            .find(|p| p.is_file())
    })
}

/// Whether `game`, found in `dir`, can start: supported here, the
/// launcher's components in place, a NAOMI 2 game's cartridge key and BIOS.
pub fn check(paths: &HubPaths, game: &Game, dir: &Path, config: &HubConfig) -> Result<()> {
    if let Support::Blocked(why) = game.support_on(Host::current()) {
        bail!("{} can't start yet: {why}", game.title);
    }
    check_components(game, paths)?;
    if let Route::Flycast { set } = game.route {
        if !dir.join(format!("{set}.zip")).is_file() {
            bail!(
                "{} needs {set}.zip (the cartridge key) next to the {set}/ folder in {}",
                game.title,
                dir.display()
            );
        }
        if config.paths[0].as_ref().is_none_or(|b| !b.is_file()) {
            bail!(
                "{} needs the NAOMI 2 BIOS (naomi2.zip): run with --naomi2-bios <file>",
                game.title
            );
        }
    }
    Ok(())
}

/// Build the runtime folder and write the game's files.
pub fn prepare(
    paths: &HubPaths,
    game: &Game,
    entry: &Entry<Game>,
    settings: &Settings,
    config: &HubConfig,
    display: Display,
) -> Result<Prepared> {
    check(paths, game, &entry.dir, config)?;
    let rt = paths.runtime(game.slug);
    let ops = runtime::plan(game, &entry.dir, &rt, &linkfarm::list)
        .with_context(|| format!("reading {}", entry.dir.display()))?;
    if rt.is_dir() {
        for d in linkfarm::dangling(&rt)? {
            linkfarm::remove_link(&d)?;
        }
    }
    linkfarm::apply(&rt, &ops, Occupied::Refuse)
        .with_context(|| format!("building {}", rt.display()))?;
    let saves_dir = paths.saves(game.slug);
    saves::sync_before(game, &rt, &saves_dir, Host::current())
        .with_context(|| format!("syncing saves from {}", saves_dir.display()))?;
    if Host::current() == Host::Windows {
        clear_readonly_tree(&rt);
    }
    let wal_root = paths.wal_root();
    let places = Places {
        runtime: rt.clone(),
        wal_root: wal_root.clone(),
        wheel: (game.route == Route::Lindbergh && display == Display::Screen)
            .then(|| crate::input::lindbergh_wheel(paths))
            .flatten(),
        naomi2_bios: config.paths[0].clone(),
        wal_port: free_wal_port(DEFAULT_WAL_PORT),
    };
    let nic =
        session::default_interface(&fs::read_to_string("/proc/net/route").unwrap_or_default());
    let plan = launch::plan(
        game,
        &entry.dir,
        &places,
        &paths.components(),
        settings,
        &nic,
        display == Display::Headless,
        Host::current(),
    );
    for (file, text) in &plan.files {
        fsx::write_atomic(file, text).with_context(|| format!("writing {}", file.display()))?;
    }
    // the plan's links go in the runtime or in windowsarcadeloader's root
    for root in [rt.clone(), paths.wal_root()] {
        let mut links = Vec::new();
        for (at, target) in plan.links.iter().filter(|(at, _)| at.starts_with(&root)) {
            if let Some(d) = at.parent() {
                links.push(Op::Dir(d.to_path_buf()));
            }
            links.push(Op::Link {
                target: target.clone(),
                at: at.clone(),
            });
        }
        if !links.is_empty() {
            linkfarm::apply(&root, &links, Occupied::Refuse)
                .with_context(|| format!("building {}", root.display()))?;
        }
    }
    let first_start = game.first_start_marker().map(|m| rt.join(m));
    Ok(Prepared {
        game: *game,
        plan,
        route: game.route,
        libraries: config.libraries.clone(),
        writable: vec![paths.data.clone()],
        runtime: rt,
        wal_root,
        components_bin: paths.components.join("bin"),
        saves_dir,
        first_start,
    })
}

/// The Linux command line: gamescope, then bubblewrap with every library
/// folder read-only (no loader can write to the player's dumps) and the
/// `writable` folders bound back writable, then the game. With a ReShade
/// effect, gamescope runs with the plan's `HOME` and the game with
/// `user_home` (see [`Plan::gamescope_home`]).
pub fn command_line(
    plan: &Plan,
    libraries: &[PathBuf],
    writable: &[PathBuf],
    bwrap: bool,
    user_home: &str,
) -> Vec<String> {
    CommandLine {
        gamescope: plan.gamescope.clone(),
        homes: plan
            .gamescope_home
            .clone()
            .map(|home| (home, user_home.to_string())),
        read_only: bwrap.then(|| libraries.to_vec()),
        writable: writable.to_vec(),
        cpus: None,
    }
    .argv(&plan.game.program, &plan.game.args)
}

/// The log of a game's runs (the command, the loaders' output, the end), in
/// its runtime folder `runtime`.
pub fn log_path(runtime: &Path) -> PathBuf {
    runtime.join("session.log")
}

/// How long a stopping game gets to save and quit.
const GRACE: Duration = Duration::from_secs(8);

/// How long after a first start's marker appears the game is started
/// again (so the file is complete).
const MARKER_SETTLE: Duration = Duration::from_secs(10);

/// Run the game until it exits or `stop` is set; then stop everything the
/// session started. A game on its first start (see
/// [`Game::first_start_marker`]) is started again, once, as soon as that
/// start has written its marker.
pub fn run(p: &Prepared, feed: &Feed, stop: &AtomicBool) -> Result<Outcome> {
    let started = std::time::SystemTime::now();
    let log: supervise::Log = Arc::new(Mutex::new(fs::File::create(log_path(&p.runtime))?));
    let marker = p.first_start.clone().filter(|m| !m.exists());
    let first_start = marker.is_some();
    let res = run_once(p, feed, stop, &log, marker).and_then(|out| {
        if !starts_again(first_start, &out.ended, stop) {
            return Ok(out);
        }
        writeln!(log.lock().unwrap(), "# starting again")?;
        run_once(p, feed, stop, &log, None)
    });
    if let Some(data_dir) = p.writable.first() {
        cleanup_stale_subst_drives(data_dir);
    }
    append_wal_logs(
        &mut *log.lock().unwrap(),
        p.route,
        &p.wal_root,
        &p.runtime,
        started,
    );
    match saves::sync_after(&p.game, &p.runtime, &p.saves_dir, Host::current()) {
        Ok(written) if !written.is_empty() => {
            let _ = writeln!(
                log.lock().unwrap(),
                "# saves written to {}: {}",
                p.saves_dir.display(),
                written.join(", ")
            );
        }
        Ok(_) => {}
        Err(e) => {
            let _ = writeln!(
                log.lock().unwrap(),
                "# warning: saving to {} failed: {e}",
                p.saves_dir.display()
            );
        }
    }
    res
}

/// Whether a first start that ended with `ended` is started again: when
/// its marker stopped it, and the player didn't ask to stop meanwhile.
fn starts_again(first_start: bool, ended: &Ended, stop: &AtomicBool) -> bool {
    first_start && matches!(ended, Ended::Watcher(_)) && !stop.load(Ordering::SeqCst)
}

/// Sets up what `game`'s first start needs (`stage` hears which), prepares
/// it and runs it (`starting` hears when) until it ends or `stop`; `None`
/// when stopped before the game was started.
#[allow(clippy::too_many_arguments)]
pub fn play(
    paths: &HubPaths,
    game: &Game,
    entry: &Entry<Game>,
    settings: &Settings,
    config: &HubConfig,
    display: Display,
    feed: &Feed,
    stop: &AtomicBool,
    stage: impl Fn(Setup),
    starting: impl FnOnce(),
) -> Result<Option<(Prepared, Outcome)>> {
    let stopped = || stop.load(Ordering::SeqCst);
    for setup in setup_needed(paths, game) {
        if stopped() {
            return Ok(None);
        }
        stage(setup);
        let done = set_up(paths, setup, stop);
        if stopped() {
            return Ok(None);
        }
        done?;
    }
    if stopped() {
        return Ok(None);
    }
    let prepared = prepare(paths, game, entry, settings, config, display)?;
    starting();
    let out = run(&prepared, feed, stop)?;
    Ok(Some((prepared, out)))
}

/// How a run ended for the player: a game that closed by itself at once
/// didn't start (Windows refuses a program whose runtime is missing
/// without a window or a message), and the reason is in its log.
pub fn verdict(p: &Prepared, out: &Outcome) -> Result<(), String> {
    if out.ended != Ended::Itself {
        return Ok(());
    }
    let log = fs::read_to_string(log_path(&p.runtime)).unwrap_or_default();
    session::early_end(out.ran, &out.status.to_string(), &log).map_or(Ok(()), Err)
}

/// The command the session starts: on Linux [`command_line`], on Windows
/// the game's own (no gamescope, no bubblewrap).
fn session_argv(p: &Prepared) -> Vec<String> {
    let plan = &p.plan;
    if Host::current() == Host::Windows {
        return std::iter::once(plan.game.program.to_string_lossy().into_owned())
            .chain(plan.game.args.iter().cloned())
            .collect();
    }
    let bwrap = which("bwrap").is_some();
    let user_home = std::env::var("HOME").unwrap_or_default();
    command_line(plan, &p.libraries, &p.writable, bwrap, &user_home)
}

/// Prepends `dir` ahead of `current` in a `PATH` environment string.
fn prepend_path(dir: &Path, current: Option<&std::ffi::OsStr>) -> Option<std::ffi::OsString> {
    let mut paths = vec![dir.to_path_buf()];
    if let Some(cur) = current.filter(|c| !c.is_empty()) {
        paths.extend(std::env::split_paths(cur));
    }
    std::env::join_paths(paths).ok()
}

fn run_once(
    p: &Prepared,
    feed: &Feed,
    stop: &AtomicBool,
    log: &supervise::Log,
    marker: Option<PathBuf>,
) -> Result<Outcome> {
    let argv = session_argv(p);
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .current_dir(&p.plan.game.cwd)
        .envs(p.plan.game.env.iter().map(|(k, v)| (k, v)))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(if p.plan.input_pipe.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
    if Host::current() == Host::Linux && p.components_bin.is_dir() {
        let base = p
            .plan
            .game
            .env
            .iter()
            .find(|(k, _)| k == "PATH")
            .map(|(_, v)| std::ffi::OsString::from(v))
            .or_else(|| std::env::var_os("PATH"));
        if let Some(joined) = prepend_path(&p.components_bin, base.as_deref()) {
            cmd.env("PATH", joined);
        }
    }
    writeln!(log.lock().unwrap(), "# {}", argv.join(" "))?;
    let tag = Tag::new("INITIALD_SESSION", p.runtime.to_string_lossy());
    let group = Group::spawn(&mut cmd, &tag).map_err(|e| match e.kind() {
        // the SDK names the missing program
        std::io::ErrorKind::NotFound => anyhow::Error::from(e),
        _ => anyhow::Error::from(e).context(format!("starting {}", argv[0])),
    })?;
    let mut feed = feed.start(p.plan.input_pipe);
    let mut watch = Watch {
        marker,
        marker_at: None,
        flycast: matches!(p.route, Route::Flycast { .. }) && Host::current() == Host::Linux,
    };
    let opts = Options {
        stop,
        log: Arc::clone(log),
        grace: GRACE,
        sink: None,
    };
    Ok(supervise::run(group, feed.as_mut(), &mut watch, opts)?)
}

/// What a run knows of the game: a first start's marker, and whether it
/// is Flycast on Linux.
struct Watch {
    marker: Option<PathBuf>,
    marker_at: Option<Instant>,
    // only Linux stops Flycast on its own
    #[cfg_attr(not(target_os = "linux"), expect(dead_code))]
    flycast: bool,
}

impl Watcher for Watch {
    /// Once the first start's marker has settled: stop, to start again.
    fn check(&mut self, _group: &Group) -> Option<String> {
        let marker = self.marker.as_ref()?;
        match self.marker_at {
            None if marker.exists() => self.marker_at = Some(Instant::now()),
            Some(t) if t.elapsed() > MARKER_SETTLE => {
                return Some("first start done (system file written)".into());
            }
            _ => {}
        }
        None
    }

    /// Linux, Flycast: Flycast alone, which saves and quits (stopping
    /// gamescope with it lets gamescope's reaper kill Flycast before it has
    /// saved). Otherwise the session.
    fn ask_to_stop(&mut self, group: &Group) {
        #[cfg(target_os = "linux")]
        if self.flycast
            && let Some(pid) = flycast(group)
        {
            group.terminate_one(pid);
            return;
        }
        group.terminate();
    }

    /// Linux, Flycast: while Flycast runs; then what is left is ended at
    /// once (gamescope 3.17 crashes, dumping core, on its way out once its
    /// game is gone). Otherwise until the session ends.
    fn saving(&mut self, _group: &Group) -> bool {
        #[cfg(target_os = "linux")]
        if self.flycast {
            return flycast(_group).is_some();
        }
        true
    }
}

/// Flycast's process in the session.
#[cfg(target_os = "linux")]
fn flycast(group: &Group) -> Option<u32> {
    group
        .members()
        .into_iter()
        .find(|m| {
            m.argv
                .first()
                .and_then(|a| Path::new(a).file_name())
                .is_some_and(|n| n == "flycast")
        })
        .map(|m| m.pid)
}

#[cfg(test)]
mod host_tests {
    use super::*;
    use initiald_core::catalog::{GameId, game};

    #[test]
    fn the_ringedge_games_need_visual_cpp_2008_on_windows() {
        let windir = tempfile::tempdir().unwrap();
        let sxs = windir.path().join("WinSxS");
        fs::create_dir(&sxs).unwrap();
        for id in [GameId::Id6, GameId::Id7, GameId::Id8] {
            assert!(needs_vc2008(game(id), windir.path()));
        }
        // the other games carry their runtimes (Zero) or need none from Windows
        for id in [
            GameId::Id1,
            GameId::Zero,
            GameId::TheArcade3,
            GameId::TheArcade5,
        ] {
            assert!(!needs_vc2008(game(id), windir.path()));
        }
        // an older Visual C++ 2008 (RTM, 9.0.21022) is not enough
        let rtm = "x86_microsoft.vc90.crt_1fc8b3b9a1e18e3b_9.0.21022.8_none_bcb86ed6ac711f91";
        fs::create_dir(sxs.join(rtm)).unwrap();
        assert!(needs_vc2008(game(GameId::Id8), windir.path()));
        let sp1 = "x86_Microsoft.VC90.CRT_1fc8b3b9a1e18e3b_9.0.30729.6161_none_50934f2ebcb7eb57";
        fs::create_dir(sxs.join(sp1)).unwrap();
        assert!(!needs_vc2008(game(GameId::Id8), windir.path()));
    }

    #[test]
    fn the_ringedge_games_need_xaudio2_2_3_on_windows() {
        let windir = tempfile::tempdir().unwrap();
        let wow = windir.path().join("SysWOW64");
        fs::create_dir(&wow).unwrap();
        for id in [GameId::Id6, GameId::Id7, GameId::Id8] {
            assert!(needs_xaudio23(game(id), windir.path()), "{id:?}");
        }
        // Zero creates XAudio2 2.7 only in its server box, which isn't run
        for id in [GameId::Id1, GameId::Zero, GameId::TheArcade5] {
            assert!(!needs_xaudio23(game(id), windir.path()), "{id:?}");
        }
        // Windows' own XAudio2 2.9 is a different DLL
        fs::write(wow.join("xaudio2_9.dll"), b"").unwrap();
        assert!(needs_xaudio23(game(GameId::Id8), windir.path()));
        fs::write(wow.join("xaudio2_3.dll"), b"").unwrap();
        assert!(!needs_xaudio23(game(GameId::Id8), windir.path()));
    }

    #[test]
    fn a_ringedge_first_start_on_windows_installs_both_runtimes_in_order() {
        let t = tempfile::tempdir().unwrap();
        let paths = crate::paths::in_dir(t.path());
        let windir = t.path().join("Windows");
        fs::create_dir_all(windir.join("WinSxS")).unwrap();
        fs::create_dir_all(windir.join("SysWOW64")).unwrap();
        let id8 = game(GameId::Id8);
        // a development build without the installers: nothing to run, the
        // start's check names what is missing instead
        assert_eq!(windows_setup_needed(&paths, id8, &windir), []);
        for f in [paths.vcredist(), paths.directx_setup()] {
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(f, b"").unwrap();
        }
        assert_eq!(
            windows_setup_needed(&paths, id8, &windir),
            [Setup::VisualCpp2008, Setup::DirectX]
        );
        // a PC with Visual C++ 2008 but no DirectX runtime (issue #1)
        let sp1 = "x86_microsoft.vc90.crt_1fc8b3b9a1e18e3b_9.0.30729.6161_none_50934f2ebcb7eb57";
        fs::create_dir(windir.join("WinSxS").join(sp1)).unwrap();
        assert_eq!(windows_setup_needed(&paths, id8, &windir), [Setup::DirectX]);
        fs::write(windir.join("SysWOW64/xaudio2_3.dll"), b"").unwrap();
        assert_eq!(windows_setup_needed(&paths, id8, &windir), []);
        assert_eq!(
            windows_setup_needed(&paths, game(GameId::Zero), &windir),
            []
        );
    }

    #[test]
    #[cfg(windows)]
    fn a_lindbergh_game_on_windows_is_refused_before_any_build() {
        let t = tempfile::tempdir().unwrap();
        let paths = crate::paths::in_dir(t.path());
        for id in [GameId::Id4, GameId::Id5] {
            assert_eq!(setup_needed(&paths, game(id)), [], "{id:?}");
        }
    }

    #[test]
    fn a_stopped_build_stops_its_own_container_only() {
        let name = build_container();
        assert_eq!(name, format!("rea-initiald-build-{}", std::process::id()));
        let build = build_command(
            Path::new("/p/build-components.sh"),
            Path::new("/d/c"),
            &name,
        );
        let args: Vec<_> = build.get_args().collect();
        assert_eq!(args, ["/p/build-components.sh", "/d/c", "lindbergh"]);
        let env: Vec<_> = build.get_envs().collect();
        assert_eq!(env, [("REA_BUILD_NAME".as_ref(), Some(name.as_ref()))]);
        let stop = stop_container(Path::new("/usr/bin/docker"), &name);
        assert_eq!(stop.get_program(), "/usr/bin/docker");
        let args: Vec<_> = stop.get_args().collect();
        assert_eq!(args, ["stop", "--time", "2", name.as_str()]);
    }

    #[test]
    fn a_stop_during_the_first_starts_restart_starts_nothing_again() {
        let stop = AtomicBool::new(false);
        let marker = Ended::Watcher("first start done".into());
        assert!(starts_again(true, &marker, &stop));
        assert!(!starts_again(false, &marker, &stop), "no first start");
        assert!(!starts_again(true, &Ended::Itself, &stop));
        stop.store(true, Ordering::SeqCst);
        assert!(!starts_again(true, &marker, &stop), "stopped meanwhile");
    }

    #[test]
    fn a_stop_before_the_game_starts_sets_nothing_up_and_starts_nothing() {
        let t = tempfile::tempdir().unwrap();
        let paths = crate::paths::in_dir(t.path());
        // Initial D 5's first start would build lindbergh-loader
        let g = game(GameId::Id5);
        let dir = t.path().join("lib/id5");
        let entry = Entry {
            file: dir.join(g.main_file),
            dir,
            found: rea_launcher::library::Found::Known {
                game: g,
                edition: &g.editions[0],
            },
        };
        let stop = AtomicBool::new(true);
        let ran = play(
            &paths,
            g,
            &entry,
            &Settings::default(),
            &HubConfig::new(&crate::paths::FIELDS),
            Display::Headless,
            &Feed::None,
            &stop,
            |s| panic!("set up {s:?} after the stop"),
            || panic!("started after the stop"),
        )
        .unwrap();
        assert!(ran.is_none());
        assert!(!paths.runtime(g.slug).exists());
    }

    #[test]
    fn free_wal_port_checks_tcp_and_udp_through_zero_echo_ports() {
        // Issue #13 / #21: Hyper-V / WinNAT UDP excluded ranges on +105 or +112
        // must move the block past 33700.
        assert_eq!(
            free_wal_port_with(33700, |_| true, |p| p != 33700 + 105),
            33900
        );
        assert_eq!(
            free_wal_port_with(33700, |p| p != 33700 + 112, |_| true),
            33900
        );
        assert_eq!(free_wal_port_with(33700, |_| true, |_| true), 33700);
    }

    #[test]
    fn append_wal_logs_copies_fresh_payload_and_daemon_logs_into_session_log() {
        let t = tempfile::tempdir().unwrap();
        let started = std::time::SystemTime::now() - Duration::from_secs(2);
        let wal_dir = t
            .path()
            .join("wal/run/alls/initial-d-arcade-stage-zero-ver-2");
        let rt = t.path().join("runtimes/zero");
        fs::create_dir_all(&wal_dir).unwrap();
        fs::create_dir_all(rt.join("AppData")).unwrap();
        fs::write(
            wal_dir.join("wal-alls.log"),
            "idz: userdb on 127.0.0.1:33807\nudp: sendto 192.168.149.255 port 40257: loopback\n",
        )
        .unwrap();
        fs::write(rt.join("AppData/amdaemon.log"), "Exception check\n").unwrap();
        let mut out = Vec::new();
        append_wal_logs(
            &mut out,
            Route::Wal {
                system: "seganu",
                profile: "initial-d-arcade-stage-zero-ver-2",
            },
            &t.path().join("wal"),
            &rt,
            started,
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("# --- wal-alls.log ---"), "{text}");
        assert!(text.contains("idz: userdb on 127.0.0.1:33807"), "{text}");
        assert!(text.contains("# --- amdaemon.log ---"), "{text}");
        assert!(text.contains("Exception check"), "{text}");
    }

    #[test]
    fn clear_readonly_tree_makes_copied_runtime_files_writable() {
        let t = tempfile::tempdir().unwrap();
        let dump_dir = t.path().join("dump/data");
        let dump_file = dump_dir.join("asset.bin");
        fs::create_dir_all(&dump_dir).unwrap();
        fs::write(&dump_file, b"rom").unwrap();
        let mut dp = fs::metadata(&dump_file).unwrap().permissions();
        dp.set_readonly(true);
        fs::set_permissions(&dump_file, dp).unwrap();

        let rt = t.path().join("rt");
        let f = rt.join("package/playaccount.dat");
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        fs::write(&f, b"init").unwrap();
        let mut perms = fs::metadata(&f).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&f, perms).unwrap();
        linkfarm::apply(
            &rt,
            &[Op::Link {
                target: dump_dir.clone(),
                at: rt.join("data"),
            }],
            Occupied::Refuse,
        )
        .unwrap();

        clear_readonly_tree(&rt);
        assert!(!fs::metadata(&f).unwrap().permissions().readonly());
        fs::File::options().write(true).open(&f).unwrap();
        // Never touches read-only files inside linked/junctioned dump folders.
        assert!(fs::metadata(&dump_file).unwrap().permissions().readonly());
        // Restore writability before tempdir drop on Windows.
        let mut dp = fs::metadata(&dump_file).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        dp.set_readonly(false);
        fs::set_permissions(&dump_file, dp).unwrap();
    }

    #[test]
    fn prepend_path_puts_bundled_components_bin_first() {
        let bin = Path::new("/pkg/components/bin");
        let existing = std::env::join_paths(["/usr/local/bin", "/usr/bin"]).unwrap();
        let joined = prepend_path(bin, Some(&existing)).unwrap();
        let split: Vec<PathBuf> = std::env::split_paths(&joined).collect();
        assert_eq!(
            split,
            [
                PathBuf::from("/pkg/components/bin"),
                PathBuf::from("/usr/local/bin"),
                PathBuf::from("/usr/bin"),
            ]
        );
        let only = prepend_path(bin, None).unwrap();
        let split_only: Vec<PathBuf> = std::env::split_paths(&only).collect();
        assert_eq!(split_only, [PathBuf::from("/pkg/components/bin")]);
    }
}

#[cfg(all(test, unix))]
mod golden;

// the Linux command line (gamescope, bubblewrap)
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use initiald_core::catalog::{GameId, game};
    use initiald_core::launch::Components;
    use std::path::Path;

    #[test]
    fn the_library_is_bound_read_only_around_the_game() {
        let places = Places {
            runtime: "/d/rt/id6".into(),
            wal_root: "/d/wal".into(),
            wheel: None,
            naomi2_bios: None,
            wal_port: DEFAULT_WAL_PORT,
        };
        let c = Components {
            lindbergh: "/c/l".into(),
            wal: "/c/wal".into(),
            runner: "/c/r".into(),
            winetricks: "/c/w".into(),
            flycast: "/c/f".into(),
            shaders: "/c/s".into(),
        };
        let plan = launch::plan(
            game(GameId::Id6),
            Path::new("/lib/x"),
            &places,
            &c,
            &Settings::default(),
            "eth0",
            true,
            Host::Linux,
        );
        let v = command_line(
            &plan,
            &["/lib".into(), "/naomi".into()],
            &["/lib/data".into()],
            true,
            "/home/p",
        );
        let s = v.join(" ");
        assert!(s.starts_with("gamescope -w 1360 -h 768 "), "{s}");
        // the launcher's data inside a library is bound back writable
        assert!(s.contains(" -- env ENABLE_GAMESCOPE_WSI=0 DISABLE_GAMESCOPE_WSI=1 bwrap --dev-bind / / --ro-bind-try /lib /lib --ro-bind-try /naomi /naomi --bind /lib/data /lib/data /c/wal/arcade-launcher run "), "{s}");
        let plain = command_line(&plan, &["/lib".into()], &[], false, "/home/p");
        assert!(!plain.join(" ").contains("bwrap"));
        // the CRT effect: gamescope with the runtime's HOME, the game with the player's
        let crt = Settings {
            crt: rea_launcher::gamescope::Crt::Lottes,
            ..Settings::default()
        };
        let plan = launch::plan(
            game(GameId::Id6),
            Path::new("/lib/x"),
            &places,
            &c,
            &crt,
            "eth0",
            true,
            Host::Linux,
        );
        let s = command_line(&plan, &["/lib".into()], &[], true, "/home/p").join(" ");
        assert!(
            s.starts_with("env HOME=/d/rt/id6/gamescope-home gamescope "),
            "{s}"
        );
        assert!(
            s.contains(
                " -- env HOME=/home/p ENABLE_GAMESCOPE_WSI=0 DISABLE_GAMESCOPE_WSI=1 bwrap "
            ),
            "{s}"
        );
    }

    /// A stand-in gamescope whose reaper kills its child at once on TERM,
    /// running a stand-in Flycast that needs a second to save on TERM.
    /// Returns whether Flycast saved when the run was stopped.
    #[cfg(target_os = "linux")]
    fn flycast_saves_on_stop(flycast: bool) -> bool {
        let t = tempfile::tempdir().unwrap();
        let saved = t.path().join("saved");
        let script = format!(
            "trap 'kill -KILL $child; exit 0' TERM\n\
             bash -c 'exec -a flycast sh -c \"trap \\\"sleep 1; touch {saved}; exit 0\\\" TERM; \
             while :; do sleep 0.05; done\"' &\n\
             child=$!\nwait $child\n",
            saved = saved.display()
        );
        let mut cmd = Command::new("sh");
        cmd.args(["-c", &script]);
        let group = Group::spawn(
            &mut cmd,
            &Tag::new("INITIALD_TEST", t.path().to_string_lossy()),
        )
        .unwrap();
        let stop = AtomicBool::new(false);
        let mut watch = Watch {
            marker: None,
            marker_at: None,
            flycast,
        };
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(500));
                stop.store(true, std::sync::atomic::Ordering::SeqCst);
            });
            let log: supervise::Log = Arc::new(Mutex::new(std::io::sink()));
            let opts = Options {
                stop: &stop,
                log,
                grace: GRACE,
                sink: None,
            };
            supervise::run(group, &mut Hold::default(), &mut watch, opts).unwrap();
        });
        saved.exists()
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_stop_asks_flycast_alone_so_it_saves() {
        assert!(flycast_saves_on_stop(true));
        assert!(
            !flycast_saves_on_stop(false),
            "the control: TERM to the whole session loses the save"
        );
    }

    #[test]
    fn append_wal_logs_preserves_daemon_head_and_game_tail_when_long() {
        let t = tempfile::tempdir().unwrap();
        let wal_root = t.path().join("wal");
        let rt = t.path().join("rt");
        let run_dir = wal_root.join("run/alls/initial-d-arcade-stage-zero-ver-2");
        fs::create_dir_all(&run_dir).unwrap();
        fs::create_dir_all(&rt).unwrap();

        let mut content = String::new();
        content.push_str("[amdaemon.exe] alls: amdaemon devices emulated\n");
        for i in 0..130 {
            content.push_str(&format!("[InitialD0_DX11_Nu.exe] iat: hook #{i}\n"));
        }
        content.push_str("[InitialD0_DX11_Nu.exe] game final line\n");
        fs::write(run_dir.join("wal-alls.log"), content).unwrap();

        let mut out = Vec::new();
        append_wal_logs(
            &mut out,
            Route::Wal {
                system: "seganu",
                profile: "initial-d-arcade-stage-zero-ver-2",
            },
            &wal_root,
            &rt,
            std::time::SystemTime::now(),
        );
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("[amdaemon.exe] alls: amdaemon devices emulated"),
            "daemon head should be preserved (#24), got:\n{text}"
        );
        assert!(text.contains("[InitialD0_DX11_Nu.exe] game final line"));
    }

    #[test]
    fn stale_subst_target_matches_only_launcher_data_dir() {
        let data = Path::new(r"C:\Users\jay\AppData\Local\rea-initiald");
        assert_eq!(
            stale_subst_target(
                r"\??\C:\Users\jay\AppData\Local\rea-initiald\runtimes\ta5\AMFS",
                data
            ),
            Some(r"C:\Users\jay\AppData\Local\rea-initiald\runtimes\ta5\AMFS")
        );
        assert_eq!(stale_subst_target(r"\Device\HarddiskVolume3", data), None);
        assert_eq!(
            stale_subst_target(r"\??\C:\Users\jay\AppData\Local\rea-initiald-other\x", data),
            None
        );
        assert_eq!(stale_subst_target(r"\??\E:\Games\External", data), None);
    }
}
