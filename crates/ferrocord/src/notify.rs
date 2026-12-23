//! Windows toast notifications, shown through PowerShell's WinRT bridge (no
//! extra crates). Toasts come from the AppUserModelID `Ferrocord`, registered
//! on first use under `HKCU\Software\Classes\AppUserModelId\Ferrocord` (that key
//! sets the sender name and icon, `assets/icon.png`); `ferrocord uninstall`
//! removes it.
//! shortcut: one powershell.exe per toast; fine for rare keyword hits, use a
//! WinRT crate if toasts become frequent.

use parking_lot::RwLock;

use crate::config::Config;

/// Deep link to a message: `discord://-/channels/<guild|@me>/<channel>/<message>`.
pub fn message_link(guild_id: Option<&str>, channel_id: &str, message_id: &str) -> String {
    format!(
        "discord://-/channels/{}/{channel_id}/{message_id}",
        guild_id.unwrap_or("@me")
    )
}

/// Shows a notification, unless it's quiet hours. Clicking it opens `url`,
/// where that works. Returns whether it was shown; an error only warns.
pub fn toast(config: &RwLock<Config>, title: &str, body: &str, url: &str) -> bool {
    !quiet(config) && show(title, body, url)
}

/// Whether it's quiet hours now.
pub fn quiet(config: &RwLock<Config>) -> bool {
    minute_of_day().is_some_and(|now| config.read().quiet_at(now))
}

/// Minutes since midnight on the PC's clock.
#[cfg(unix)]
fn minute_of_day() -> Option<u16> {
    unsafe extern "C" {
        // Not in the libc crate for these systems.
        fn tzset();
    }
    // SAFETY: plain calls; `tm` is a C struct of integers and a pointer, valid
    // when zeroed, and `localtime_r` writes only to it.
    let now = unsafe {
        let at = libc::time(std::ptr::null_mut());
        let mut now: libc::tm = std::mem::zeroed();
        // `localtime_r` alone may miss a time zone changed since we started.
        tzset();
        if libc::localtime_r(&at, &mut now).is_null() {
            return None;
        }
        now
    };
    u16::try_from(now.tm_hour * 60 + now.tm_min).ok()
}

/// Minutes since midnight on the PC's clock.
#[cfg(windows)]
fn minute_of_day() -> Option<u16> {
    // SAFETY: a plain call that fills in a struct of integers.
    let now = unsafe {
        let mut now = std::mem::zeroed();
        windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut now);
        now
    };
    Some(now.wHour * 60 + now.wMinute)
}

/// Show a toast; clicking it opens `url`. Fire-and-forget: errors only warn.
/// Returns whether the program that shows it started.
#[cfg(windows)]
fn show(title: &str, body: &str, url: &str) -> bool {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    if cfg!(test) {
        return true; // plugin tests must not pop real toasts
    }
    // Values travel in env vars and are XML-escaped in PowerShell, so message
    // text can't break the script or the toast XML.
    const SCRIPT: &str = r#"
$k = 'HKCU:\Software\Classes\AppUserModelId\Ferrocord'
if (-not (Test-Path $k)) { New-Item -Path $k -Force > $null }
Set-ItemProperty -LiteralPath $k -Name DisplayName -Value 'Ferrocord'
if ($env:FC_ICON) { Set-ItemProperty -LiteralPath $k -Name IconUri -Value $env:FC_ICON }
[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] > $null
[Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime] > $null
$e = { [Security.SecurityElement]::Escape($args[0]) }
$logo = if ($env:FC_ICON) { "<image placement='appLogoOverride' src='$(& $e ([Uri]$env:FC_ICON).AbsoluteUri)'/>" } else { '' }
$x = New-Object Windows.Data.Xml.Dom.XmlDocument
$x.LoadXml("<toast activationType='protocol' launch='$(& $e $env:FC_URL)'><visual><binding template='ToastGeneric'><text>$(& $e $env:FC_TITLE)</text><text>$(& $e $env:FC_BODY)</text>$logo</binding></visual></toast>")
[Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('Ferrocord').Show([Windows.UI.Notifications.ToastNotification]::new($x))
"#;
    let spawned = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
        .env("FC_ICON", icon_path().unwrap_or_default())
        .env("FC_TITLE", title)
        .env("FC_BODY", body)
        .env("FC_URL", url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
    if let Err(e) = &spawned {
        tracing::warn!("toast failed: {e}");
    }
    spawned.is_ok()
}

/// The toast icon, written once to `<config>/ferrocord/icon.png` (Windows reads
/// it from a file path). `None` if it can't be written: the toast still shows.
#[cfg(windows)]
fn icon_path() -> Option<std::ffi::OsString> {
    const ICON: &[u8] = include_bytes!("../assets/icon.png");
    let path = ferrocord_core::ca::default_ca_dir().ok()?.join("icon.png");
    if std::fs::metadata(&path).map(|m| m.len()).ok() != Some(ICON.len() as u64) {
        std::fs::write(&path, ICON).ok()?;
    }
    Some(path.into_os_string())
}

/// Show a notification through the desktop's `notify-send`. Errors only warn.
/// shortcut: clicking it doesn't open `url`; that needs a D-Bus connection kept
/// open until the click.
#[cfg(target_os = "linux")]
fn show(title: &str, body: &str, _url: &str) -> bool {
    use std::process::{Command, Stdio};
    if cfg!(test) {
        return true; // plugin tests must not pop real notifications
    }
    let mut cmd = Command::new("notify-send");
    // `--`: message text can start with a dash.
    cmd.args(["--app-name=Ferrocord", "--", title, &escape_markup(body)])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    match cmd.spawn() {
        Ok(mut child) => {
            // On a thread, to reap the process without holding up the proxy.
            std::thread::spawn(move || child.wait());
            true
        }
        Err(e) => {
            tracing::warn!("notification failed (is notify-send installed?): {e}");
            false
        }
    }
}

/// Notification bodies can hold markup; message text must show as typed.
#[cfg(target_os = "linux")]
fn escape_markup(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Show a notification through AppleScript. Errors only warn.
/// shortcut: clicking it doesn't open `url`; that needs a signed app of our own.
#[cfg(target_os = "macos")]
fn show(title: &str, body: &str, _url: &str) -> bool {
    use std::process::{Command, Stdio};
    if cfg!(test) {
        return true; // plugin tests must not pop real notifications
    }
    let mut cmd = Command::new("/usr/bin/osascript");
    // The text travels as arguments, never as part of the script.
    cmd.args([
        "-e",
        "on run argv",
        "-e",
        "display notification (item 2 of argv) with title (item 1 of argv)",
        "-e",
        "end run",
        "--",
        title,
        body,
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    match cmd.spawn() {
        Ok(mut child) => {
            // On a thread, to reap the process without holding up the proxy.
            std::thread::spawn(move || child.wait());
            true
        }
        Err(e) => {
            tracing::warn!("notification failed: {e}");
            false
        }
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn show(_title: &str, _body: &str, _url: &str) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn notification_text_is_not_markup() {
        assert_eq!(escape_markup("<b>a & b"), "&lt;b&gt;a &amp; b");
    }

    #[test]
    fn nothing_is_shown_in_quiet_hours() {
        let config = |text: &str| RwLock::new(toml::from_str::<Config>(text).unwrap());
        let shown = |config: &RwLock<Config>| toast(config, "title", "body", "url");
        assert!(shown(&config("")));
        assert!(minute_of_day().unwrap() < 24 * 60);
        // Two halves of the day: it's always one of them.
        let half = |from: &str, to: &str| {
            config(&format!(
                "[quiet_hours]\nenabled = true\nfrom = \"{from}\"\nto = \"{to}\"\n"
            ))
        };
        let before = minute_of_day();
        let (day, night) = (
            shown(&half("06:00", "18:00")),
            shown(&half("18:00", "06:00")),
        );
        // Unless one of them began just now.
        assert!(day != night || minute_of_day() != before);
    }

    #[test]
    fn links_guild_and_dm_messages() {
        assert_eq!(
            message_link(Some("1"), "2", "3"),
            "discord://-/channels/1/2/3"
        );
        assert_eq!(message_link(None, "2", "3"), "discord://-/channels/@me/2/3");
    }
}
