//! Launching Windows installers and uninstallers with elevation.
//!
//! Programs under `C:\Program Files` and MSI installs need admin rights.
//! `Start-Process -Verb RunAs` asks Windows for the UAC prompt. The launcher
//! waits for the started process only (not for apps that the installer opens
//! at the end) and reports its exit code, so a declined prompt or a cancelled
//! wizard is never mistaken for success.

use anyhow::Result;
#[cfg(windows)]
use anyhow::Context;
use std::path::Path;

const EXIT_CANCELLED: i32 = 1223;

#[cfg(windows)]
pub fn find_powershell() -> String {
    let candidates = [
        r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
        r"C:\Windows\SysWOW64\WindowsPowerShell\v1.0\powershell.exe",
    ];
    for c in candidates {
        if std::path::Path::new(c).exists() {
            return c.to_string();
        }
    }
    "powershell.exe".to_string()
}

#[cfg(windows)]
fn run_elevated_exe(file: &str, args: Option<&str>) -> Result<i32> {
    let arg_part = match args {
        Some(a) if !a.is_empty() => format!(" -ArgumentList '{}'", ps_sq(a)),
        _ => String::new(),
    };
    let script = format!(
        "$ErrorActionPreference = 'Stop'; try {{ $p = Start-Process -FilePath '{}'{} -Verb RunAs -PassThru; $null = $p.Handle; $p.WaitForExit(); exit $p.ExitCode }} catch {{ $c = 1; $i = $_.Exception.InnerException; if ($i -is [System.ComponentModel.Win32Exception]) {{ $c = $i.NativeErrorCode }}; if ($c -eq 0) {{ $c = 1 }}; [Console]::Error.WriteLine($_.Exception.Message); exit $c }}",
        ps_sq(file),
        arg_part
    );
    let status = std::process::Command::new(find_powershell())
        .args(["-NoProfile", "-Command", &script])
        .status()
        .context("Failed to launch elevated program")?;
    status
        .code()
        .context("The elevated program did not report an exit code")
}

#[cfg(not(windows))]
fn run_elevated_exe(_file: &str, _args: Option<&str>) -> Result<i32> {
    anyhow::bail!("Elevation is only supported on Windows")
}

pub(crate) fn ps_sq(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        out.push(c);
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            out.push(c);
        }
    }
    out
}

fn win_quote(path: &str) -> String {
    format!("\"{}\"", path.replace('"', ""))
}

fn extract_guid(s: &str) -> Option<String> {
    let start = s.find('{')?;
    let end = s[start..].find('}')? + start;
    let inner = &s[start + 1..end];
    let valid = inner.len() == 36 && inner.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
    valid.then(|| s[start..=end].to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InstallerKind {
    Inno,
    Nsis,
    Burn,
    Unknown,
}

fn kind_from_bytes(data: &[u8]) -> InstallerKind {
    let has = |needle: &[u8]| {
        data.windows(needle.len())
            .any(|w| w[0] == needle[0] && w == needle)
    };
    if has(b"Inno Setup Setup Data") || has(b"InnoSetupLdrWindow") {
        InstallerKind::Inno
    } else if has(b"NullsoftInst") {
        InstallerKind::Nsis
    } else if has(b".wixburn") {
        InstallerKind::Burn
    } else {
        InstallerKind::Unknown
    }
}

fn detect_kind(path: &Path) -> InstallerKind {
    use std::io::Read;
    let mut buf = Vec::new();
    if let Ok(file) = std::fs::File::open(path) {
        let _ = file.take(8 * 1024 * 1024).read_to_end(&mut buf);
    }
    kind_from_bytes(&buf)
}

fn silent_args(kind: InstallerKind) -> &'static str {
    match kind {
        InstallerKind::Inno => "/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /SP-",
        InstallerKind::Burn => "/quiet /norestart",
        InstallerKind::Nsis | InstallerKind::Unknown => "/S",
    }
}

/// Run an installer (.exe or .msi) elevated and wait for it to finish.
pub fn run_installer(installer_path: &Path) -> Result<()> {
    run_installer_with(installer_path, false)
}

/// Like `run_installer`; `interactive` shows the installer's own window
/// instead of installing silently in the background. Fails when the UAC
/// prompt is declined or the installer reports anything but success.
pub fn run_installer_with(installer_path: &Path, interactive: bool) -> Result<()> {
    let path = installer_path.to_string_lossy().to_string();
    let is_msi = installer_path
        .extension()
        .and_then(|s| s.to_str())
        .map(|e| e.eq_ignore_ascii_case("msi"))
        .unwrap_or(false);
    let (file, args): (String, Option<String>) = if is_msi {
        let flags = if interactive { "" } else { " /qn /norestart" };
        (
            "msiexec.exe".to_string(),
            Some(format!("/i {}{}", win_quote(&path), flags)),
        )
    } else if interactive {
        (path, None)
    } else {
        let kind = detect_kind(installer_path);
        (path, Some(silent_args(kind).to_string()))
    };
    let code = run_elevated_exe(&file, args.as_deref())?;
    match code {
        0 | 3010 | 1641 => Ok(()),
        EXIT_CANCELLED => anyhow::bail!("The administrator prompt was declined, so nothing was installed"),
        other => anyhow::bail!("The installer exited with code {other}; it was cancelled or failed"),
    }
}

/// Run the uninstaller recorded in the Windows uninstall registry.
///
/// Registry values look like:
/// - `"C:\...\unins000.exe"`            (NSIS)
/// - `MsiExec.exe /I{GUID}`             (MSI - needs `/X` to uninstall)
/// - `"C:\...\uninstall.exe" /I`        (Burn bundle - needs `/X`)
///
/// When `interactive` is true, silent flags (`/S`, `/qn`) are omitted so the
/// user sees the uninstaller UI and can cancel.
///
/// Returns false when the string does not describe something we can run.
/// Many uninstallers copy themselves to %TEMP% and exit at once, so for those
/// only a declined UAC prompt is an error here; callers must confirm the app
/// is really gone.
pub fn run_uninstaller(uninstall_string: &str, interactive: bool) -> Result<bool> {
    let s = uninstall_string.trim();
    if s.is_empty() {
        return Ok(false);
    }

    let lower = s.to_lowercase();
    if lower.contains("msiexec") {
        let Some(guid) = extract_guid(s) else {
            return Ok(false);
        };
        let silent = if interactive { "" } else { " /qn /norestart" };
        let code = run_elevated_exe("msiexec.exe", Some(&format!("/X{}{}", guid, silent)))?;
        return match code {
            0 | 3010 | 1641 | 1605 => Ok(true),
            EXIT_CANCELLED | 1602 => anyhow::bail!("The uninstall was cancelled"),
            other => anyhow::bail!("The uninstaller exited with code {other}"),
        };
    }

    let mut parts = s.split_whitespace();
    let exe = parts.next().unwrap_or("").trim_matches('"');
    if exe.is_empty() {
        return Ok(false);
    }
    let exe_path = Path::new(exe);
    if !exe_path.exists() {
        return Ok(false);
    }

    let tail: Vec<&str> = parts.collect();
    let mut args: Vec<String> = Vec::new();
    for a in tail {
        if a.eq_ignore_ascii_case("/I") {
            args.push("/X".to_string());
        } else if !a.eq_ignore_ascii_case("/X") {
            args.push(a.to_string());
        }
    }
    let arg_str = if interactive {
        args.join(" ")
    } else if args.is_empty() {
        "/S".to_string()
    } else {
        args.join(" ")
    };

    let code = run_elevated_exe(exe, Some(&arg_str))?;
    if code == EXIT_CANCELLED {
        anyhow::bail!("The administrator prompt was declined, so nothing was uninstalled");
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ps_sq_doubles_ascii_and_typographic_single_quotes() {
        assert_eq!(ps_sq("a'b"), "a''b");
        assert_eq!(ps_sq("a\u{2019}b"), "a\u{2019}\u{2019}b");
        assert_eq!(ps_sq("a\u{2018}b\u{201A}c\u{201B}d"), "a\u{2018}\u{2018}b\u{201A}\u{201A}c\u{201B}\u{201B}d");
    }

    #[test]
    fn ps_sq_leaves_expansion_characters_alone() {
        assert_eq!(ps_sq("C:\\x\\$(calc)`n.exe"), "C:\\x\\$(calc)`n.exe");
    }

    #[test]
    fn installer_body_for_hostile_path_stays_inside_one_literal() {
        let hostile = "C:\\t\\a';calc;'.exe";
        let quoted = ps_sq(hostile);
        assert_eq!(quoted, "C:\\t\\a'';calc;''.exe");
        assert!(!quoted.replace("''", "").contains('\''));
    }

    #[test]
    fn extract_guid_accepts_only_a_real_guid() {
        assert_eq!(
            extract_guid("MsiExec.exe /X{A1B2C3D4-E5F6-7890-ABCD-EF1234567890}"),
            Some("{A1B2C3D4-E5F6-7890-ABCD-EF1234567890}".to_string())
        );
        assert_eq!(
            extract_guid("MsiExec.exe /I{A1B2C3D4-E5F6-7890-ABCD-EF1234567890}"),
            Some("{A1B2C3D4-E5F6-7890-ABCD-EF1234567890}".to_string())
        );
        assert_eq!(extract_guid("msiexec /x {';calc;'}"), None);
        assert_eq!(extract_guid("msiexec /x"), None);
        assert_eq!(extract_guid("msiexec /x {A1B2C3D4-E5F6-7890-ABCD-EF123456789}"), None);
    }

    #[test]
    fn installer_family_is_detected_from_markers() {
        assert_eq!(kind_from_bytes(b"MZ....Inno Setup Setup Data (6.2.2)...."), InstallerKind::Inno);
        assert_eq!(kind_from_bytes(b"MZ....NullsoftInst...."), InstallerKind::Nsis);
        assert_eq!(kind_from_bytes(b"MZ....\x00.wixburn\x00...."), InstallerKind::Burn);
        assert_eq!(kind_from_bytes(b"MZ plain"), InstallerKind::Unknown);
        assert_eq!(kind_from_bytes(b""), InstallerKind::Unknown);
    }

    #[test]
    fn silent_switches_match_each_family() {
        assert_eq!(silent_args(InstallerKind::Inno), "/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /SP-");
        assert_eq!(silent_args(InstallerKind::Nsis), "/S");
        assert_eq!(silent_args(InstallerKind::Burn), "/quiet /norestart");
        assert_eq!(silent_args(InstallerKind::Unknown), "/S");
    }
}
