use anyhow::{bail, Context, Result};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegDeleteTreeW, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER,
    HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE, REG_DWORD,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, WaitForSingleObject, CREATE_NO_WINDOW, PROCESS_SYNCHRONIZE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetWindowThreadProcessId, MessageBoxW, PostMessageW, MB_ICONINFORMATION, MB_OK,
    WM_CLOSE,
};

const TASK_NAME: &str = "GameShim";
const APPMODEL_ERROR_NO_PACKAGE: u32 = 15700;
const MSIX_STARTUP_REG_SUBKEY: &str = concat!(
    r"Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppModel\",
    r"SystemAppData\DigitalGraffitiLLC.GameShim_vckq86w1vyjae\GameShimStartupTask"
);
const UNINSTALL_REG_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\GameShim";

static IS_MSIX_CACHE: OnceLock<bool> = OnceLock::new();

/// Detects at runtime whether `GameShim` is executing inside a packaged MSIX container
/// (Microsoft Store edition) via `GetCurrentPackageFullName`.
pub fn is_running_as_msix() -> bool {
    *IS_MSIX_CACHE.get_or_init(|| unsafe {
        let kernel32_name: Vec<u16> = "kernel32.dll\0".encode_utf16().collect();
        let hmod = GetModuleHandleW(kernel32_name.as_ptr());
        if hmod.is_null() {
            return false;
        }
        let proc = GetProcAddress(hmod, b"GetCurrentPackageFullName\0".as_ptr());
        let Some(func_ptr) = proc else {
            return false;
        };
        type GetCurrentPackageFullNameFn = unsafe extern "system" fn(*mut u32, *mut u16) -> u32;
        let func: GetCurrentPackageFullNameFn = core::mem::transmute(func_ptr);
        let mut len: u32 = 0;
        let rc = func(&mut len, core::ptr::null_mut());
        rc != APPMODEL_ERROR_NO_PACKAGE
    })
}

/// Resolves the canonical `gameshim.exe` binary path to register for login startup
/// (normalizing `gameshim-live.exe` shadow copies back to `gameshim.exe` when present).
pub fn canonical_exe_path() -> Result<PathBuf> {
    let cur = std::env::current_exe().context("Failed to query current executable path")?;
    if let Some(name) = cur.file_name().and_then(|n| n.to_str()) {
        if name.eq_ignore_ascii_case("gameshim-live.exe") {
            let sibling = cur.with_file_name("gameshim.exe");
            if sibling.is_file() {
                return Ok(sibling);
            }
        }
    }
    Ok(cur)
}

/// Resolves a writable `gameshim.log` path:
/// - Workspace root when running inside `<repo>/target/{release,debug}`
/// - `%LOCALAPPDATA%\DigitalGraffiti\GameShim\gameshim.log` when running inside MSIX (`WindowsApps`)
///   or installed under `Program Files`
/// - Alongside `gameshim.exe` when running from a writable portable folder (with `%LOCALAPPDATA%` fallback)
pub fn resolve_log_file_path() -> PathBuf {
    if !is_running_as_msix() {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(exe_dir) = exe.parent() {
                if let Some(repo_root) = exe_dir.parent().and_then(Path::parent) {
                    if repo_root.join("Cargo.toml").is_file() {
                        return repo_root.join("gameshim.log");
                    }
                }

                let dir_lower = exe_dir.to_string_lossy().to_ascii_lowercase();
                let in_protected_dir = dir_lower.contains("\\program files")
                    || dir_lower.contains("\\windowsapps\\");
                if !in_protected_dir {
                    return exe_dir.join("gameshim.log");
                }
            }
        }
    }

    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        let dir = PathBuf::from(local_app_data)
            .join("DigitalGraffiti")
            .join("GameShim");
        let _ = std::fs::create_dir_all(&dir);
        return dir.join("gameshim.log");
    }

    std::env::temp_dir().join("gameshim.log")
}

/// Checks whether login auto-start is enabled (via Windows `StartupTask` state in MSIX mode,
/// or Windows Task Scheduler in standalone/Admin mode).
pub fn is_startup_enabled() -> bool {
    if is_running_as_msix() {
        return is_msix_startup_enabled();
    }
    Command::new("schtasks.exe")
        .args(["/Query", "/TN", TASK_NAME])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn is_msix_startup_enabled() -> bool {
    unsafe {
        let subkey = to_wide(MSIX_STARTUP_REG_SUBKEY);
        let mut hkey: HKEY = core::ptr::null_mut();
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut hkey) != 0 {
            // Before user toggles in Settings, default matches AppxManifest StartupTask Enabled="true"
            return true;
        }
        let val_name = to_wide("State");
        let mut data: u32 = 0;
        let mut data_len = core::mem::size_of::<u32>() as u32;
        let mut reg_type: u32 = 0;
        let rc = RegQueryValueExW(
            hkey,
            val_name.as_ptr(),
            core::ptr::null(),
            &mut reg_type,
            &mut data as *mut u32 as *mut u8,
            &mut data_len,
        );
        RegCloseKey(hkey);
        if rc == 0 && reg_type == REG_DWORD {
            // StartupTaskState: 2 = Enabled, 4 = EnabledByPolicy; 0/1/3 = Disabled variants
            data == 2 || data == 4
        } else {
            true
        }
    }
}

/// Opens Windows Settings -> Apps -> Startup (`ms-settings:startupapps`) for MSIX StartupTask control.
pub fn open_windows_startup_settings() {
    let _ = Command::new("explorer.exe")
        .arg("ms-settings:startupapps")
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}

/// Registers an elevated (`HighestAvailable`), unlimited-duration (`PT0S`) Windows Logon Scheduled Task
/// so standalone/installed `GameShim` launches silently into the system tray at login with zero UAC prompt.
pub fn enable_startup() -> Result<PathBuf> {
    if is_running_as_msix() {
        open_windows_startup_settings();
        return canonical_exe_path();
    }

    let exe_path = canonical_exe_path()?;
    let work_dir = exe_path
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));

    let domain = std::env::var("USERDOMAIN").unwrap_or_default();
    let username = std::env::var("USERNAME").unwrap_or_default();
    let user_id = if !domain.is_empty() && !username.is_empty() {
        format!("{domain}\\{username}")
    } else if !username.is_empty() {
        username
    } else {
        bail!("Could not determine current Windows USERNAME for logon task");
    };

    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Author>Digital Graffiti LLC</Author>
    <Description>GameShim zero-config dynamic CCD/SMT &amp; GPU telemetry daemon</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      <UserId>{user_id}</UserId>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user_id}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>true</StartWhenAvailable>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>6</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{exe}</Command>
      <WorkingDirectory>{wd}</WorkingDirectory>
    </Exec>
  </Actions>
</Task>
"#,
        user_id = xml_escape(&user_id),
        exe = xml_escape(&exe_path.to_string_lossy()),
        wd = xml_escape(&work_dir.to_string_lossy()),
    );

    let xml_path = std::env::temp_dir().join("gameshim-startup-task.xml");
    let mut utf16_bytes = Vec::with_capacity(2 + xml.len() * 2);
    utf16_bytes.extend_from_slice(&[0xFF, 0xFE]);
    for u in xml.encode_utf16() {
        utf16_bytes.extend_from_slice(&u.to_le_bytes());
    }
    std::fs::write(&xml_path, &utf16_bytes)
        .with_context(|| format!("Failed to write temporary task XML {}", xml_path.display()))?;

    let output = Command::new("schtasks.exe")
        .args([
            "/Create",
            "/F",
            "/TN",
            TASK_NAME,
            "/XML",
            &xml_path.to_string_lossy(),
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .context("Failed to execute schtasks.exe")?;

    let _ = std::fs::remove_file(&xml_path);

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "schtasks /Create failed (run GameShim as Administrator to register logon task): {}",
            stderr.trim()
        );
    }

    Ok(exe_path)
}

/// Removes the `GameShim` Windows Logon Scheduled Task.
pub fn disable_startup() -> Result<()> {
    if is_running_as_msix() {
        open_windows_startup_settings();
        return Ok(());
    }
    if !is_startup_enabled() {
        return Ok(());
    }
    let output = Command::new("schtasks.exe")
        .args(["/Delete", "/F", "/TN", TASK_NAME])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .context("Failed to execute schtasks.exe")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("schtasks /Delete failed: {}", stderr.trim());
    }
    Ok(())
}

/// Gracefully shuts down any running `GameShim` tray daemon and waits for its OS process to exit.
pub fn stop_running_tray_instance() {
    unsafe {
        let about_cls = to_wide("GameShimAboutDialogWindow");
        let about_hwnd = FindWindowW(about_cls.as_ptr(), core::ptr::null());
        if !about_hwnd.is_null() {
            let _ = PostMessageW(about_hwnd, WM_CLOSE, 0, 0);
        }

        let tray_cls = to_wide("GameShimTrayHiddenWindow");
        let tray_hwnd = FindWindowW(tray_cls.as_ptr(), core::ptr::null());
        if !tray_hwnd.is_null() {
            let mut tray_pid: u32 = 0;
            GetWindowThreadProcessId(tray_hwnd, &mut tray_pid);
            let proc_handle = if tray_pid != 0 && tray_pid != std::process::id() {
                OpenProcess(PROCESS_SYNCHRONIZE, 0, tray_pid)
            } else {
                core::ptr::null_mut()
            };

            let _ = PostMessageW(tray_hwnd, WM_CLOSE, 0, 0);

            if !proc_handle.is_null() {
                // Wait up to 4 seconds for worker thread join & process handle release
                WaitForSingleObject(proc_handle, 4000);
                CloseHandle(proc_handle);
            } else {
                for _ in 0..25 {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    if FindWindowW(tray_cls.as_ptr(), core::ptr::null()).is_null() {
                        break;
                    }
                }
            }
        }
    }
}

/// Uninstalls the standalone `C:\Program Files\GameShim` installation (invoked by Windows Installed Apps).
///
/// Uses the standard Windows two-stage temp-copy pattern:
/// 1. When invoked from `C:\Program Files\GameShim\gameshim.exe`, copies itself to `%TEMP%`,
///    spawns the temp copy with `--install-dir`, and exits immediately so `gameshim.exe` is unlocked.
/// 2. The `%TEMP%` copy stops the tray process, deletes `C:\Program Files\GameShim` synchronously,
///    cleans up shortcuts/tasks/registry/logs, shows confirmation, and self-deletes from `%TEMP%`.
pub fn uninstall_standalone_installation(
    quiet: bool,
    relayed_install_dir: Option<PathBuf>,
) -> Result<()> {
    let temp_dir = std::env::temp_dir();
    let _ = std::env::set_current_dir(&temp_dir);

    let cur_exe = std::env::current_exe().context("Failed to locate current executable")?;

    // Stage 1: If we are still executing inside the install directory (not %TEMP%), relay to %TEMP% and exit.
    if relayed_install_dir.is_none() {
        if let Some(exe_dir) = cur_exe.parent() {
            let temp_canon = std::fs::canonicalize(&temp_dir).unwrap_or_else(|_| temp_dir.clone());
            let dir_canon =
                std::fs::canonicalize(exe_dir).unwrap_or_else(|_| exe_dir.to_path_buf());

            if !dir_canon
                .to_string_lossy()
                .eq_ignore_ascii_case(&temp_canon.to_string_lossy())
            {
                let temp_exe =
                    temp_dir.join(format!("gameshim-uninstaller-{}.exe", std::process::id()));
                std::fs::copy(&cur_exe, &temp_exe).with_context(|| {
                    format!("Failed to stage uninstaller to {}", temp_exe.display())
                })?;

                let mut cmd = Command::new(&temp_exe);
                cmd.current_dir(&temp_dir)
                    .arg("--elevated")
                    .arg("uninstall")
                    .arg("--install-dir")
                    .arg(exe_dir);
                if quiet {
                    cmd.arg("--quiet");
                }
                cmd.spawn()
                    .context("Failed to launch staged uninstaller from %TEMP%")?;
                return Ok(());
            }
        }
    }

    // Stage 2: Running from %TEMP% — stop tray, remove tasks/shortcuts/registry/logs, and delete install dir!
    stop_running_tray_instance();
    let _ = disable_startup();

    if let Some(prog_data) = std::env::var_os("ProgramData") {
        let lnk = PathBuf::from(prog_data)
            .join(r"Microsoft\Windows\Start Menu\Programs\GameShim.lnk");
        let _ = std::fs::remove_file(lnk);
    }

    unsafe {
        let subkey = to_wide(UNINSTALL_REG_SUBKEY);
        let mut hkey: HKEY = core::ptr::null_mut();
        if RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            core::ptr::null(),
            0,
            KEY_WRITE,
            &mut hkey,
        ) == 0
        {
            let _ = RegDeleteTreeW(hkey, subkey.as_ptr());
            RegCloseKey(hkey);
        }
    }

    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        let app_dir = PathBuf::from(local_app_data)
            .join("DigitalGraffiti")
            .join("GameShim");
        let _ = std::fs::remove_dir_all(&app_dir);
        if let Some(dg_dir) = app_dir.parent() {
            // Remove parent DigitalGraffiti folder only if empty (preserves SpyVault or other apps)
            let _ = std::fs::remove_dir(dg_dir);
        }
    }

    if let Some(ref target_dir) = relayed_install_dir {
        for _ in 0..50 {
            if !target_dir.exists() {
                break;
            }
            if let Ok(entries) = std::fs::read_dir(&target_dir) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.is_dir() {
                        let _ = std::fs::remove_dir_all(&p);
                    } else {
                        let _ = std::fs::remove_file(&p);
                    }
                }
            }
            if std::fs::remove_dir(&target_dir).is_ok() || !target_dir.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(80));
        }

        // If File Explorer still holds an open directory handle on the empty folder, retry briefly in background
        if target_dir.exists() {
            let ps_cleanup = format!(
                "for ($i = 0; $i -lt 30; $i++) {{ \
                   Remove-Item -LiteralPath '{}' -Recurse -Force -ErrorAction SilentlyContinue; \
                   if (-not (Test-Path -LiteralPath '{}')) {{ break }}; \
                   Start-Sleep -Milliseconds 500 \
                 }}",
                target_dir.to_string_lossy().replace('\'', "''"),
                target_dir.to_string_lossy().replace('\'', "''")
            );
            let _ = Command::new("powershell.exe")
                .current_dir(&temp_dir)
                .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", &ps_cleanup])
                .creation_flags(CREATE_NO_WINDOW)
                .spawn();
        }
    }

    if !quiet {
        unsafe {
            let msg = to_wide(
                "GameShim has been uninstalled and all CPU/GPU scheduling defaults are restored.",
            );
            let caption = to_wide("GameShim Uninstall");
            MessageBoxW(
                core::ptr::null_mut(),
                msg.as_ptr(),
                caption.as_ptr(),
                MB_OK | MB_ICONINFORMATION,
            );
        }
    }

    // Finally, clean up our own temporary uninstaller executable from %TEMP% after exit
    if relayed_install_dir.is_some() {
        let self_cleanup = format!(
            "Start-Sleep -Milliseconds 800; Remove-Item -LiteralPath '{}' -Force -ErrorAction SilentlyContinue",
            cur_exe.to_string_lossy().replace('\'', "''")
        );
        let _ = Command::new("powershell.exe")
            .current_dir(&temp_dir)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                &self_cleanup,
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }

    Ok(())
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(core::iter::once(0)).collect()
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}
