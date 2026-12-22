//! Start a Discord client that routes its traffic through Ferrocord (milestone 7).
//!
//! On Windows, Phoenix (2.0.101493+) ignores proxy env vars; it is routed by the
//! system PAC that `install` sets, so for it `launch` just makes sure the proxy
//! runs first. The `HTTPS_PROXY` env we set only helps programs that read it
//! (curl, a custom `launch -- <cmd>`). On Linux, Phoenix does read it, and that is
//! what routes it. An Electron client needs the Chromium `--proxy-server=`
//! flag instead; add it to your own `launch -- <cmd>`.
//!
//! For a custom install,
//! pass the client command: `ferrocord launch -- C:\path\to\Discord.exe`.

use std::process::Command;

use anyhow::Result;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
use anyhow::bail;

/// Discord channels: (name, folder under `%LOCALAPPDATA%`, launcher stub).
pub const CLIENTS: [(&str, &str, &str); 3] = [
    ("stable", "Discord", "Discord.exe"),
    ("canary", "DiscordCanary", "DiscordCanary.exe"),
    ("ptb", "DiscordPTB", "DiscordPTB.exe"),
];

/// Build the command that starts the client, told to use the proxy at `addr`.
/// `args` is an explicit client command (everything after `launch --`), or empty
/// to auto-detect. `channel` ("stable"/"canary"/"ptb") picks which installed
/// client to detect; `None` takes the first one found. `real_build` (set when
/// the overlay will be loaded) detects the installed Phoenix build itself
/// rather than the launcher stub.
pub fn command(
    args: &[String],
    addr: &str,
    channel: Option<&str>,
    real_build: bool,
) -> Result<Command> {
    let mut cmd = match args.split_first() {
        // A Discord shortcut (which `install` wraps) runs a launcher stub, which
        // starts the build and exits; the overlay has to go into the build.
        Some((prog, rest))
            if real_build
                && let Some(build) =
                    launcher_build(std::path::Path::new(prog), &local_app_data()) =>
        {
            let mut c = Command::new(build);
            c.args(build_args(rest));
            c
        }
        Some((prog, rest)) => {
            let mut c = Command::new(prog);
            c.args(rest);
            c
        }
        None => detect(channel, real_build)?,
    };
    let proxy = format!("http://{addr}");
    cmd.envs([
        // Both spellings: tools disagree on which one they read.
        ("HTTPS_PROXY", proxy.as_str()),
        ("https_proxy", proxy.as_str()),
        // Loopback stays direct, so the client can still reach us and itself.
        ("NO_PROXY", "localhost,127.0.0.1,::1"),
    ]);
    Ok(cmd)
}

/// The overlay's file name, if there's an overlay for this system.
pub const OVERLAY: Option<&str> = if cfg!(windows) {
    Some("ferrocord_ui.dll")
} else if cfg!(target_os = "linux") {
    Some("libferrocord_ui.so")
} else {
    None
};

/// The overlay library, which ships beside the executable. `cargo install`
/// doesn't build it, so it can be missing.
fn overlay_library() -> Result<std::path::PathBuf> {
    use anyhow::Context;
    let name = OVERLAY.context("no overlay for this system")?;
    Ok(std::env::current_exe()?.with_file_name(name))
}

/// Whether the overlay can be loaded at all: its library is in place.
pub fn overlay_available() -> bool {
    overlay_library().is_ok_and(|library| library.is_file())
}

/// Has the dynamic linker load the overlay into the client, and into whatever
/// starts it: the overlay does nothing in any program but Phoenix itself.
#[cfg(target_os = "linux")]
pub fn preload_overlay(cmd: &mut Command) -> Result<()> {
    let library = overlay_library()?;
    let preload = preload_list(&library, std::env::var_os("LD_PRELOAD").as_deref())?;
    cmd.env("LD_PRELOAD", preload);
    Ok(())
}

/// `LD_PRELOAD` with our library added to what's already there.
#[cfg(target_os = "linux")]
fn preload_list(
    library: &std::path::Path,
    already: Option<&std::ffi::OsStr>,
) -> Result<std::ffi::OsString> {
    use std::os::unix::ffi::OsStrExt;
    // The list has no way to quote these.
    anyhow::ensure!(
        !library
            .as_os_str()
            .as_bytes()
            .iter()
            .any(|b| b" :".contains(b)),
        "the overlay can't be loaded from a folder with a space or colon in its name ({})",
        library.display()
    );
    let mut list = library.as_os_str().to_owned();
    if let Some(already) = already.filter(|a| !a.is_empty()) {
        list.push(":");
        list.push(already);
    }
    Ok(list)
}

/// Whether `cmd` runs a Phoenix build (`phoenix-<version>\<exe>`), the only
/// program the overlay belongs in: `launch -- <cmd>` can start anything.
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub fn is_phoenix(cmd: &Command) -> bool {
    std::path::Path::new(cmd.get_program())
        .parent()
        .and_then(|dir| dir.file_name())
        .is_some_and(|dir| dir.to_string_lossy().starts_with("phoenix-"))
}

/// The same program, arguments and environment as `cmd`, as a fresh command.
pub fn copy(cmd: &Command) -> Command {
    let mut c = Command::new(cmd.get_program());
    c.args(cmd.get_args());
    c.envs(cmd.get_envs().filter_map(|(k, v)| Some((k, v?))));
    c
}

/// Inject the adjacent overlay DLL into a newly launched client.
/// On an error the client isn't left running.
pub fn start(cmd: Command) -> Result<()> {
    use anyhow::Context;
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut cmd = cmd;
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            CREATE_SUSPENDED, CreateEventW, WaitForSingleObject,
        };

        // Phoenix can create its swap chain before an ordinary post-spawn
        // injection reaches it. Start its primary thread suspended so the UI
        // hooks are installed before GPUI creates its window and swap chain.
        let ready_name = format!(
            "Local\\FerrocordUiReady-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        );
        let ready_wide: Vec<u16> = std::ffi::OsStr::new(&ready_name)
            .encode_wide()
            .chain(Some(0))
            .collect();
        // SAFETY: the event name is a live NUL-terminated UTF-16 string.
        let ready_event = unsafe { CreateEventW(std::ptr::null(), 1, 0, ready_wide.as_ptr()) };
        if ready_event.is_null() {
            anyhow::bail!("creating the overlay startup event failed");
        }
        cmd.env("FERROCORD_UI_READY_EVENT", &ready_name);
        cmd.creation_flags(CREATE_SUSPENDED);
        let mut child = match cmd.spawn().context("starting the Discord client") {
            Ok(child) => child,
            Err(error) => {
                // SAFETY: `ready_event` was returned by CreateEventW above.
                unsafe { CloseHandle(ready_event) };
                return Err(error);
            }
        };
        let pid = child.id();
        let injected = inject(pid);
        let initialized = if injected.is_ok() {
            // The DLL signals after its Present hook is installed. Waiting
            // here prevents the primary thread from creating a frame first.
            // SAFETY: `ready_event` remains open for this wait.
            let result = unsafe { WaitForSingleObject(ready_event, 10_000) };
            if result == windows_sys::Win32::Foundation::WAIT_OBJECT_0 {
                Ok(())
            } else {
                Err(anyhow::anyhow!(
                    "the overlay hook did not finish initializing"
                ))
            }
        } else {
            Ok(())
        };
        // SAFETY: `ready_event` was returned by CreateEventW above.
        unsafe { CloseHandle(ready_event) };
        if let Err(error) = injected {
            let _ = child.kill();
            return Err(error);
        }
        if let Err(error) = initialized {
            let _ = child.kill();
            return Err(error);
        }
        if let Err(error) = resume_primary_thread(pid) {
            let _ = child.kill();
            return Err(error);
        }
    }
    #[cfg(not(windows))]
    cmd.spawn().context("starting the Discord client")?;
    Ok(())
}

#[cfg(windows)]
fn inject(pid: u32) -> Result<()> {
    use anyhow::Context;
    use std::ffi::CString;
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::{
            Diagnostics::Debug::WriteProcessMemory,
            LibraryLoader::{GetModuleHandleA, GetProcAddress},
            Memory::{
                MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAllocEx, VirtualFreeEx,
            },
            Threading::{
                CreateRemoteThread, OpenProcess, PROCESS_CREATE_THREAD, PROCESS_QUERY_INFORMATION,
                PROCESS_VM_OPERATION, PROCESS_VM_WRITE, WaitForSingleObject,
            },
        },
    };
    let dll = overlay_library()?;
    if !dll.is_file() {
        anyhow::bail!(
            "UI is enabled but {} is missing; install ferrocord_ui.dll beside ferrocord.exe",
            dll.display()
        );
    }
    let path = CString::new(dll.to_string_lossy().as_bytes())?;
    unsafe {
        let process = OpenProcess(
            PROCESS_CREATE_THREAD
                | PROCESS_QUERY_INFORMATION
                | PROCESS_VM_OPERATION
                | PROCESS_VM_WRITE,
            0,
            pid,
        );
        if process.is_null() {
            anyhow::bail!("opening Discord for overlay loading failed");
        }
        let remote = VirtualAllocEx(
            process,
            std::ptr::null(),
            path.as_bytes_with_nul().len(),
            MEM_COMMIT | MEM_RESERVE,
            PAGE_READWRITE,
        );
        if remote.is_null() {
            CloseHandle(process);
            anyhow::bail!("allocating remote DLL path failed");
        }
        let mut written = 0;
        if WriteProcessMemory(
            process,
            remote,
            path.as_ptr().cast(),
            path.as_bytes_with_nul().len(),
            &mut written,
        ) == 0
            || written != path.as_bytes_with_nul().len()
        {
            CloseHandle(process);
            anyhow::bail!("writing remote DLL path failed");
        }
        let kernel = GetModuleHandleA(c"kernel32.dll".as_ptr().cast());
        let load = GetProcAddress(kernel, c"LoadLibraryA".as_ptr().cast())
            .context("finding LoadLibraryA")?;
        let thread = CreateRemoteThread(
            process,
            std::ptr::null(),
            0,
            // LoadLibraryA takes one pointer and returns a handle, so it runs
            // as a thread start routine with the path as its argument.
            Some(std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                unsafe extern "system" fn(*mut std::ffi::c_void) -> u32,
            >(load)),
            remote,
            0,
            std::ptr::null_mut(),
        );
        if thread.is_null() {
            CloseHandle(process);
            anyhow::bail!("starting DLL load in Discord failed");
        }
        let waited = WaitForSingleObject(thread, 30_000);
        let mut loaded = 0;
        let got_code =
            windows_sys::Win32::System::Threading::GetExitCodeThread(thread, &mut loaded);
        if waited == windows_sys::Win32::Foundation::WAIT_OBJECT_0 {
            let _ = VirtualFreeEx(process, remote, 0, MEM_RELEASE);
        }
        CloseHandle(thread);
        CloseHandle(process);
        if waited != windows_sys::Win32::Foundation::WAIT_OBJECT_0 || got_code == 0 || loaded == 0 {
            anyhow::bail!("Discord did not finish loading ferrocord_ui.dll");
        }
    }
    Ok(())
}

/// Resumes the primary thread of a process created with `CREATE_SUSPENDED`.
#[cfg(windows)]
fn resume_primary_thread(pid: u32) -> Result<()> {
    use std::mem::size_of;
    use windows_sys::Win32::{
        Foundation::{CloseHandle, INVALID_HANDLE_VALUE},
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First,
                Thread32Next,
            },
            Threading::{OpenThread, ResumeThread, SuspendThread, THREAD_SUSPEND_RESUME},
        },
    };

    // SAFETY: the snapshot handle and entry structure are used per ToolHelp's
    // documented enumeration contract and every acquired handle is closed.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            anyhow::bail!("enumerating Discord's startup thread failed");
        }
        let mut entry = THREADENTRY32 {
            dwSize: size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        let mut found = None;
        if Thread32First(snapshot, &mut entry) != 0 {
            loop {
                if entry.th32OwnerProcessID == pid {
                    let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                    if !thread.is_null() {
                        // The primary thread already has one suspend count
                        // from CREATE_SUSPENDED. Probe each thread's count,
                        // immediately restore it, and select the pre-suspended
                        // one rather than assuming ToolHelp enumeration order.
                        let previous = SuspendThread(thread);
                        if previous != u32::MAX {
                            let _ = ResumeThread(thread);
                            CloseHandle(thread);
                            if previous > 0 {
                                found = Some(entry.th32ThreadID);
                                break;
                            }
                        } else {
                            CloseHandle(thread);
                        }
                    }
                }
                if Thread32Next(snapshot, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snapshot);
        let Some(thread_id) = found else {
            anyhow::bail!("couldn't identify Discord's suspended startup thread");
        };
        let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, thread_id);
        if thread.is_null() {
            anyhow::bail!("opening Discord's suspended startup thread failed");
        }
        let previous = ResumeThread(thread);
        CloseHandle(thread);
        if previous == u32::MAX {
            anyhow::bail!("resuming Discord's startup thread failed");
        }
    }
    Ok(())
}

/// The per-channel launcher stub under `%LOCALAPPDATA%` (e.g.
/// `DiscordCanary\DiscordCanary.exe`). It reads `launcher_settings.toml`
/// (`distribution = "phoenix"`) and starts the current build, so it's the right
/// entry point for both Phoenix and the legacy Electron build.
///
/// The overlay, though, has to be loaded into the process that draws the
/// window, and the stub exits once the build is started. So with `real_build`
/// this starts the Phoenix build directly when there is one: the one the
/// stub would start (see [`phoenix_build`]). Updates don't need the stub: it only
/// picks an installed build, while Phoenix checks for and installs new ones as it
/// runs and records the next one to start in `install-state`.
#[cfg(windows)]
fn detect(channel: Option<&str>, real_build: bool) -> Result<Command> {
    let local = local_app_data();
    for (ch, dir, exe) in CLIENTS {
        if channel.is_some_and(|want| want != ch) {
            continue;
        }
        let root = local.join(dir);
        if real_build && let Some(build) = phoenix_build(&root, exe) {
            return Ok(Command::new(build));
        }
        let stub = root.join(exe);
        if stub.is_file() {
            return Ok(Command::new(stub));
        }
    }
    let which = channel.unwrap_or("");
    bail!(
        "no {which} Discord found under %LOCALAPPDATA%; pass the command: \
         ferrocord launch -- C:\\path\\to\\Discord.exe"
    )
}

/// `%LOCALAPPDATA%`, where Discord's channels are installed.
fn local_app_data() -> std::path::PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_default()
}

/// The Phoenix build to start in place of `prog`, if `prog` is a channel's
/// launcher stub or its `Update.exe` under `local` and the channel runs
/// Phoenix (`launcher_settings.toml` says so): see [`phoenix_build`].
fn launcher_build(prog: &std::path::Path, local: &std::path::Path) -> Option<std::path::PathBuf> {
    let same = |a: &std::path::Path, b: &std::path::Path| {
        let norm = |p: &std::path::Path| p.to_string_lossy().replace('/', "\\").to_lowercase();
        norm(a) == norm(b)
    };
    CLIENTS.iter().find_map(|(_, dir, exe)| {
        let root = local.join(dir);
        let launcher = same(prog, &root.join(exe)) || same(prog, &root.join("Update.exe"));
        let phoenix = std::fs::read_to_string(root.join("launcher_settings.toml"))
            .is_ok_and(|s| s.contains("phoenix"));
        (launcher && phoenix)
            .then(|| phoenix_build(&root, exe))
            .flatten()
    })
}

/// A launcher's arguments as the build takes them: `--processStart <exe>`
/// is for `Update.exe` and dropped, and `--process-start-args "<args>"`
/// becomes those arguments.
fn build_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--processStart" => {
                args.next();
            }
            "--process-start-args" => {
                out.extend(
                    args.next()
                        .into_iter()
                        .flat_map(|a| a.split_whitespace().map(str::to_owned)),
                );
            }
            _ => out.push(arg.clone()),
        }
    }
    out
}

/// The Phoenix build the channel's launcher would start: the version its
/// updater wrote to `install-state\phoenix.toml` (`next`), or failing that
/// the newest build there is.
pub fn phoenix_build(root: &std::path::Path, exe: &str) -> Option<std::path::PathBuf> {
    std::fs::read_to_string(root.join("install-state").join("phoenix.toml"))
        .ok()
        .and_then(|text| text.parse::<toml::Table>().ok())
        .and_then(|state| Some(state.get("next")?.as_str()?.to_owned()))
        .map(|version| root.join(format!("phoenix-{version}")).join(exe))
        .filter(|path| path.is_file())
        .or_else(|| newest_phoenix_build(root, exe))
}

/// `<root>\phoenix-<version>\<exe>` for the highest version that has the exe
/// (an update can leave the previous build beside the new one). Versions
/// compare part by part as numbers, so `2.0.100000` beats `2.0.99999`.
#[cfg_attr(not(windows), allow(dead_code))]
fn newest_phoenix_build(root: &std::path::Path, exe: &str) -> Option<std::path::PathBuf> {
    std::fs::read_dir(root)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let version: Vec<u64> = name
                .strip_prefix("phoenix-")?
                .split('.')
                .map(str::parse)
                .collect::<Result<_, _>>()
                .ok()?;
            let path = entry.path().join(exe);
            path.is_file().then_some((version, path))
        })
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, path)| path)
}

/// Whether the launcher that keeps its files in `root` is set to start Phoenix
/// rather than Electron.
#[cfg_attr(windows, allow(dead_code))]
pub fn starts_phoenix(root: &std::path::Path) -> bool {
    std::fs::read_to_string(root.join("launcher_settings.toml"))
        .ok()
        .and_then(|text| text.parse::<toml::Table>().ok())
        .is_some_and(|t| t.get("distribution").and_then(|d| d.as_str()) == Some("phoenix"))
}

#[cfg(target_os = "linux")]
fn detect(channel: Option<&str>, _real_build: bool) -> Result<Command> {
    crate::linux::detect(channel)
}

#[cfg(target_os = "macos")]
fn detect(channel: Option<&str>, _real_build: bool) -> Result<Command> {
    crate::macos::detect(channel, &format!("http://{}", crate::LISTEN))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn detect(_channel: Option<&str>, _real_build: bool) -> Result<Command> {
    bail!(
        "auto-detect isn't supported on this system; pass the client command: \
         ferrocord launch -- /path/to/discord"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn the_overlay_joins_what_is_preloaded_already() {
        let library = std::path::Path::new("/opt/f/libferrocord_ui.so");
        assert_eq!(
            preload_list(library, None).unwrap(),
            "/opt/f/libferrocord_ui.so"
        );
        assert_eq!(
            preload_list(library, Some("/a.so:/b.so".as_ref())).unwrap(),
            "/opt/f/libferrocord_ui.so:/a.so:/b.so"
        );
        assert!(preload_list(std::path::Path::new("/my apps/x.so"), None).is_err());
    }

    #[test]
    fn explicit_command_sets_proxy_env_and_no_bogus_flag() {
        let cmd = command(
            &["my-discord".into(), "--foo".into()],
            "127.0.0.1:8080",
            None,
            true,
        )
        .unwrap();

        // We run exactly what the user gave; no Chromium flag is injected.
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, ["--foo"]);
        assert!(!args.iter().any(|a| a.starts_with("--proxy-server")));

        let https_set = cmd.get_envs().any(|(k, v)| {
            k == "HTTPS_PROXY" && v.is_some_and(|v| v.to_string_lossy() == "http://127.0.0.1:8080")
        });
        assert!(https_set);
    }

    #[test]
    fn only_phoenix_builds_get_the_overlay() {
        let phoenix = |p: &std::path::Path| is_phoenix(&Command::new(p));
        let root = std::path::Path::new("DiscordCanary");
        assert!(phoenix(
            &root.join("phoenix-2.0.9").join("DiscordCanary.exe")
        ));
        assert!(!phoenix(&root.join("DiscordCanary.exe"))); // the launcher stub
        assert!(!phoenix(&root.join("app-1.0.9").join("Discord.exe"))); // Electron
        assert!(!phoenix(std::path::Path::new("curl")));
    }

    #[test]
    fn copy_keeps_program_arguments_and_environment() {
        let mut cmd = Command::new("discord");
        cmd.arg("-m").env("A", "1");
        let copied = copy(&cmd);
        assert_eq!(copied.get_program(), "discord");
        assert!(copied.get_args().eq(["-m"]));
        assert!(copied.get_envs().eq(cmd.get_envs()));
    }

    #[test]
    fn launcher_stubs_give_way_to_the_build_they_start() {
        let local = std::env::temp_dir().join(format!("ferrocord-stub-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&local);
        let root = local.join("DiscordCanary");
        for dir in ["phoenix-2.0.5", "phoenix-2.0.9", "install-state"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        for dir in ["phoenix-2.0.5", "phoenix-2.0.9"] {
            std::fs::write(root.join(dir).join("DiscordCanary.exe"), b"").unwrap();
        }
        let stub = root.join("DiscordCanary.exe");
        // Not Phoenix (the legacy app): the stub runs as given.
        std::fs::write(
            root.join("launcher_settings.toml"),
            "distribution = \"app\"\n",
        )
        .unwrap();
        assert_eq!(launcher_build(&stub, &local), None);
        std::fs::write(
            root.join("launcher_settings.toml"),
            "distribution = \"phoenix\"\n",
        )
        .unwrap();
        // No install state: the newest build.
        let newest = root.join("phoenix-2.0.9").join("DiscordCanary.exe");
        assert_eq!(launcher_build(&stub, &local), Some(newest.clone()));
        // The updater's choice wins, by Update.exe too, whatever the case.
        std::fs::write(
            root.join("install-state").join("phoenix.toml"),
            "next = \"2.0.5\"\n",
        )
        .unwrap();
        let chosen = root.join("phoenix-2.0.5").join("DiscordCanary.exe");
        assert_eq!(launcher_build(&stub, &local), Some(chosen.clone()));
        let update =
            std::path::PathBuf::from(root.join("Update.exe").to_string_lossy().to_uppercase());
        assert_eq!(launcher_build(&update, &local), Some(chosen));
        // A chosen build that isn't there yet: the newest that is.
        std::fs::write(
            root.join("install-state").join("phoenix.toml"),
            "next = \"2.0.7\"\n",
        )
        .unwrap();
        assert_eq!(launcher_build(&stub, &local), Some(newest));
        // Anything else runs as given.
        assert_eq!(
            launcher_build(
                &root.join("phoenix-2.0.9").join("DiscordCanary.exe"),
                &local
            ),
            None
        );
        std::fs::remove_dir_all(&local).unwrap();
    }

    #[test]
    fn launcher_arguments_become_the_build_arguments() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            build_args(&args(&["--processStart", "DiscordCanary.exe"])),
            Vec::<String>::new()
        );
        assert_eq!(
            build_args(&args(&[
                "--processStart",
                "Discord.exe",
                "--process-start-args",
                "--start-minimized -m"
            ])),
            args(&["--start-minimized", "-m"])
        );
        assert_eq!(build_args(&args(&["-m"])), args(&["-m"]));
    }

    #[test]
    fn newest_phoenix_build_compares_versions_as_numbers() {
        let root = std::env::temp_dir().join(format!("ferrocord-detect-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in [
            "phoenix-2.0.99999",
            "phoenix-2.0.100000",
            "phoenix-2.0.200000",
            "phoenix",
            "app-1.0.1441",
        ] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        // The newest folder has no exe (a half-finished update), so it's skipped.
        for dir in [
            "phoenix-2.0.99999",
            "phoenix-2.0.100000",
            "phoenix",
            "app-1.0.1441",
        ] {
            std::fs::write(root.join(dir).join("Discord.exe"), b"").unwrap();
        }
        let found = newest_phoenix_build(&root, "Discord.exe");
        assert_eq!(
            found,
            Some(root.join("phoenix-2.0.100000").join("Discord.exe"))
        );
        assert_eq!(newest_phoenix_build(&root, "Other.exe"), None);
        assert_eq!(
            newest_phoenix_build(&root.join("missing"), "Discord.exe"),
            None
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}
