use anyhow::{bail, Context, Result};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

const TASK_NAME: &str = "GameShim";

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

/// Resolves `gameshim.log` path (placed in workspace root if running inside `target/{release,debug}`,
/// otherwise alongside `gameshim.exe`).
pub fn resolve_log_file_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            // Check if running from `<repo>/target/release` or `<repo>/target/debug`
            if let Some(repo_root) = exe_dir.parent().and_then(Path::parent) {
                if repo_root.join("Cargo.toml").is_file() {
                    return repo_root.join("gameshim.log");
                }
            }
            return exe_dir.join("gameshim.log");
        }
    }
    PathBuf::from("gameshim.log")
}

/// Checks whether the `GameShim` Windows Task Scheduler logon task is currently registered.
pub fn is_startup_enabled() -> bool {
    Command::new("schtasks.exe")
        .args(["/Query", "/TN", TASK_NAME])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Registers an elevated (`HighestAvailable`), unlimited-duration (`PT0S`) Windows Logon Scheduled Task
/// so `GameShim` launches silently into the system tray at login with zero UAC prompt.
pub fn enable_startup() -> Result<PathBuf> {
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
    // Write UTF-16LE with BOM as expected by Task Scheduler XML parser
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

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}
