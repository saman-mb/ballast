//! Explicit, per-user login preferences only. No engine service or launchctl calls.
use std::io;
#[cfg(unix)]
use std::path::Path;

pub fn autostart(enable: bool, resume_engine: bool) -> Result<(), String> {
    let executable = std::env::current_exe().map_err(|e| e.to_string())?;
    #[cfg(target_os = "linux")]
    let executable = match (std::env::var_os("APPDIR"), std::env::var_os("APPIMAGE")) {
        // The binary inside an AppImage lives in a temporary mount.
        (Some(mount), Some(image))
            if executable.starts_with(&mount) && Path::new(&image).is_absolute() =>
        {
            image.into()
        }
        _ => executable,
    };
    let executable = executable
        .to_str()
        .filter(|s| !s.contains(char::is_control))
        .ok_or("Login requires a printable UTF-8 executable path")?;
    configure(executable, enable, resume_engine).map_err(|e| e.to_string())
}

#[cfg(unix)]
fn configure(executable: &str, enable: bool, resume: bool) -> io::Result<()> {
    let dirs = directories::BaseDirs::new().ok_or_else(|| io::Error::other("No home directory"))?;
    #[cfg(target_os = "macos")]
    let path = dirs
        .home_dir()
        .join("Library/LaunchAgents/dev.ballast.desktop.plist");
    #[cfg(target_os = "linux")]
    let path = dirs
        .config_dir()
        .join("autostart/dev.ballast.Desktop.desktop");
    save(&path, enable.then(|| entry(executable, resume)))
}

#[cfg(unix)]
const OWNER: &str = "Managed by Ballast Desktop";

#[cfg(unix)]
fn save(path: &Path, content: Option<String>) -> io::Result<()> {
    use std::{fs, io::Write};
    match fs::read_to_string(path) {
        Ok(previous) if !previous.contains(OWNER) => {
            return Err(io::Error::other(
                "An existing login entry belongs to another application",
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound && content.is_none() => return Ok(()),
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let Some(content) = content else {
        return fs::remove_file(path);
    };
    fs::create_dir_all(path.parent().unwrap())?;
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let mut file = fs::File::create_new(&tmp)?;
    let result = file
        .write_all(content.as_bytes())
        .and_then(|_| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

#[cfg(target_os = "macos")]
fn entry(executable: &str, resume: bool) -> String {
    let path = executable
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let extra = if resume {
        "<string>--resume</string>"
    } else {
        ""
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!-- {OWNER} -->
<plist version="1.0">
<dict>
  <key>Label</key><string>dev.ballast.desktop</string>
  <key>ProgramArguments</key>
  <array><string>{path}</string><string>--background</string>{extra}</array>
  <key>EnvironmentVariables</key><dict><key>BALLAST_MODE</key><string>paper</string></dict>
  <key>RunAtLoad</key><true/>
</dict>
</plist>
"#
    )
}

#[cfg(target_os = "linux")]
fn entry(executable: &str, resume: bool) -> String {
    // Desktop Entry escaping is applied before Exec argument quoting.
    let mut path = String::new();
    for ch in executable.chars() {
        match ch {
            '\\' => path.push_str(r"\\\\"),
            '"' | '$' | '`' => {
                path.push_str(r"\\");
                path.push(ch);
            }
            '%' => path.push_str("%%"),
            _ => path.push(ch),
        }
    }
    let extra = if resume { " --resume" } else { "" };
    format!(
        r#"[Desktop Entry]
# {OWNER}
Type=Application
Name=Ballast
Exec="{path}" --background{extra}
Terminal=false
"#
    )
}

#[cfg(windows)]
fn configure(executable: &str, enable: bool, resume: bool) -> io::Result<()> {
    use winreg::{enums::*, RegKey};
    const VALUE: &str = "dev.ballast.desktop";
    let current_user = RegKey::predef(HKEY_CURRENT_USER);
    let (key, _) = current_user.create_subkey(r"Software\Microsoft\Windows\CurrentVersion\Run")?;
    match key.get_value::<String, _>(VALUE) {
        Ok(v)
            if !v
                .trim_end_matches(" --resume")
                .ends_with(r#"\ballast-desktop.exe" --background"#) =>
        {
            return Err(io::Error::other(
                "An existing login entry belongs to another application",
            ))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound && !enable => return Ok(()),
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    if !enable {
        return key.delete_value(VALUE);
    }
    let extra = if resume { " --resume" } else { "" };
    let command = format!(r#""{executable}" --background{extra}"#);
    if command.encode_utf16().count() >= 260 {
        return Err(io::Error::other("Path too long for Windows startup"));
    }
    key.set_value(VALUE, &command)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn login_is_opt_in_and_does_not_take_over_other_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("login");
        let file = "/Applications/B & B/ballast-desktop";
        let desktop = entry(file, false);
        assert!(desktop.contains("--background"));
        assert!(!desktop.contains("--resume"));
        #[cfg(target_os = "macos")]
        assert!(desktop.contains("B &amp; B"));
        #[cfg(target_os = "linux")]
        assert!(desktop.contains(r#"Exec="/Applications/B & B/ballast-desktop" --background"#));
        save(&path, Some(desktop)).unwrap();
        let resume = entry(file, true);
        assert!(resume.contains("--resume"));
        assert!(!resume.contains("--live"));
        save(&path, Some(resume)).unwrap();
        save(&path, None).unwrap();
        save(&path, None).unwrap();
        assert!(!path.exists());
        std::fs::write(&path, "custom login").unwrap();
        assert!(save(&path, None).is_err());
        assert!(save(&path, Some(entry(file, false))).is_err());
        assert_eq!(std::fs::read_to_string(path).unwrap(), "custom login");
    }
}
