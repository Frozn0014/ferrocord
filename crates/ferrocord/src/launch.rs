//! Start a Discord client that routes its traffic through Ferrocord (milestone 7).
//!
//! Phoenix (2.0.101493+) ignores proxy env vars; it is routed by the system PAC
//! that `install` sets, so for it `launch` just makes sure the proxy runs first.
//! The `HTTPS_PROXY` env we set only helps programs that read it (curl, a custom
//! `launch -- <cmd>`). An Electron client needs the Chromium `--proxy-server=`
//! flag instead; add it to your own `launch -- <cmd>`.
//!
//! shortcut: auto-detect is Windows-only. For another OS or a custom install,
//! pass the client command: `ferrocord launch -- C:\path\to\Discord.exe`.

use std::process::Command;

use anyhow::{Result, bail};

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

/// Inject the adjacent overlay DLL into a newly launched client when enabled.
pub fn start(cmd: Command, enabled: bool, skip: bool) -> Result<()> {
    use anyhow::Context;
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut cmd = cmd;
    #[cfg(windows)]
    if enabled && !skip {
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
        return Ok(());
    }
    let _child = cmd.spawn().context("starting the Discord client")?;
    #[cfg(not(windows))]
    let _ = (enabled, skip);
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
    let dll = std::env::current_exe()?.with_file_name("ferrocord_ui.dll");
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
            Some(std::mem::transmute(load)),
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
/// this starts the newest `phoenix-<version>` build directly when there is
/// one. shortcut: that skips the stub's update check; Discord still updates
/// when started any other way.
#[cfg(windows)]
fn detect(channel: Option<&str>, real_build: bool) -> Result<Command> {
    let local = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_default();
    for (ch, dir, exe) in CLIENTS {
        if channel.is_some_and(|want| want != ch) {
            continue;
        }
        let root = local.join(dir);
        if real_build && let Some(build) = newest_phoenix_build(&root, exe) {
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

#[cfg(not(windows))]
fn detect(_channel: Option<&str>, _real_build: bool) -> Result<Command> {
    bail!(
        "auto-detect is Windows-only; pass the client command: \
         ferrocord launch -- /path/to/discord"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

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
