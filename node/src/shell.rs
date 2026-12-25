//! Shell selection: Linux login shell; Windows PowerShell (default), cmd, or WSL.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OsKind {
    Windows,
    Unix,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellSpec {
    pub program: String,
    pub args: Vec<String>,
    /// Canonical shell id reported to the panel: "login", "powershell", "cmd", "wsl".
    pub kind: String,
}

/// Decide which shell to run. `available` answers whether a program exists on this host
/// (PATH lookup / file existence), so this stays pure and testable on every platform.
pub fn resolve_shell<F>(
    os: OsKind,
    requested: Option<&str>,
    env_shell: Option<&str>,
    available: F,
) -> Result<ShellSpec, String>
where
    F: Fn(&str) -> bool,
{
    let req = requested
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    match os {
        OsKind::Unix => {
            let program = match req.as_deref() {
                None | Some("login") | Some("default") => env_shell
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.starts_with('-'))
                    .and_then(|s| {
                        let base = s.rsplit('/').next().unwrap_or(s);
                        if available(base) || available(s) {
                            Some(s.to_string())
                        } else {
                            None
                        }
                    })
                    .or_else(|| ["bash", "zsh", "sh"].into_iter().find(|s| available(s)).map(|s| s.to_string()))
                    .ok_or_else(|| "no login shell found".to_string())?,
                Some("bash") | Some("zsh") | Some("sh") | Some("fish") | Some("dash") => {
                    let candidate = req.clone().unwrap();
                    if !available(&candidate) {
                        return Err(format!("shell not found: {candidate}"));
                    }
                    candidate
                }
                Some(other) => return Err(format!("unsupported shell: {other}")),
            };
            Ok(ShellSpec {
                program,
                args: vec!["-l".to_string()],
                kind: "login".to_string(),
            })
        }
        OsKind::Windows => {
            match req.as_deref() {
                None | Some("powershell") | Some("default") | Some("login") => {
                    pick_windows_powershell(&available)
                }
                Some("cmd") => {
                    if !available("cmd.exe") && !available("cmd") {
                        return Err("cmd.exe not found".to_string());
                    }
                    Ok(ShellSpec {
                        program: "cmd.exe".to_string(),
                        args: Vec::new(),
                        kind: "cmd".to_string(),
                    })
                }
                Some("wsl") => {
                    if !available("wsl.exe") && !available("wsl") {
                        return Err("wsl.exe not found".to_string());
                    }
                    Ok(ShellSpec {
                        program: "wsl.exe".to_string(),
                        args: Vec::new(),
                        kind: "wsl".to_string(),
                    })
                }
                Some(other) => Err(format!("unsupported shell: {other}")),
            }
        }
    }
}

fn pick_windows_powershell<F>(available: &F) -> Result<ShellSpec, String>
where
    F: Fn(&str) -> bool,
{
    let program = if available("powershell.exe") {
        "powershell.exe"
    } else if available("pwsh.exe") {
        "pwsh.exe"
    } else if available("powershell") {
        "powershell"
    } else if available("pwsh") {
        "pwsh"
    } else {
        return Err("PowerShell not found".to_string());
    };
    Ok(ShellSpec {
        program: program.to_string(),
        args: vec!["-NoLogo".to_string()],
        kind: "powershell".to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_uses_login_shell_from_env() {
        let spec = resolve_shell(OsKind::Unix, None, Some("/bin/zsh"), |p| p == "zsh").unwrap();
        assert_eq!(spec.program, "/bin/zsh");
        assert_eq!(spec.args, vec!["-l"]);
        assert_eq!(spec.kind, "login");
    }

    #[test]
    fn unix_falls_back_when_env_shell_missing() {
        let spec = resolve_shell(OsKind::Unix, None, Some("/nonexistent/fish"), |p| p == "bash")
            .unwrap();
        assert_eq!(spec.program, "bash");
        assert_eq!(spec.args, vec!["-l"]);
    }

    #[test]
    fn unix_falls_back_to_sh() {
        let spec = resolve_shell(OsKind::Unix, None, None, |p| p == "sh").unwrap();
        assert_eq!(spec.program, "sh");
        assert_eq!(spec.args, vec!["-l"]);
    }

    #[test]
    fn unix_rejects_missing_requested_shell() {
        assert!(resolve_shell(OsKind::Unix, Some("fish"), None, |_| false).is_err());
    }

    #[test]
    fn windows_defaults_to_powershell() {
        let spec = resolve_shell(OsKind::Windows, None, None, |p| p == "powershell.exe").unwrap();
        assert_eq!(spec.program, "powershell.exe");
        assert_eq!(spec.kind, "powershell");
        assert!(spec.args.iter().any(|a| a == "-NoLogo"));
    }

    #[test]
    fn windows_detects_cmd_and_wsl() {
        let cmd = resolve_shell(OsKind::Windows, Some("cmd"), None, |p| {
            p == "powershell.exe" || p == "cmd.exe"
        })
        .unwrap();
        assert_eq!(cmd.program, "cmd.exe");
        assert_eq!(cmd.kind, "cmd");

        let wsl = resolve_shell(OsKind::Windows, Some("wsl"), None, |p| {
            p == "powershell.exe" || p == "wsl.exe"
        })
        .unwrap();
        assert_eq!(wsl.program, "wsl.exe");
        assert_eq!(wsl.kind, "wsl");
    }

    #[test]
    fn windows_powershell_falls_back_to_pwsh() {
        let spec = resolve_shell(OsKind::Windows, Some("powershell"), None, |p| p == "pwsh.exe")
            .unwrap();
        assert_eq!(spec.program, "pwsh.exe");
    }

    #[test]
    fn windows_missing_shell_is_an_error() {
        assert!(resolve_shell(OsKind::Windows, Some("wsl"), None, |_| false).is_err());
        assert!(resolve_shell(OsKind::Windows, Some("bogus"), None, |_| true).is_err());
    }
}
