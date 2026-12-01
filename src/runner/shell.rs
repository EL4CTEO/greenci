//! How a `run:` script becomes a command line, per shell, as documented
//! for GitHub's runners.

use crate::util::Os;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellSpec {
    /// Program and arguments; `{0}` stands for the script file.
    pub argv: Vec<String>,
    /// For `cmd`: the rest of the command line, passed without quoting.
    pub raw_tail: Option<String>,
    pub extension: &'static str,
    /// Windows PowerShell 5 only reads UTF-8 scripts that start with a BOM.
    pub bom: bool,
    kind: Kind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Posix,
    PowerShell,
    Cmd,
    Other,
}

impl ShellSpec {
    /// The script as it is written to disk.
    pub fn wrap(&self, script: &str) -> String {
        match self.kind {
            Kind::PowerShell => format!(
                "$ErrorActionPreference = 'stop'\n{script}\nif ((Test-Path -LiteralPath variable:\\LASTEXITCODE)) {{ exit $LASTEXITCODE }}\n"
            ),
            Kind::Cmd => format!("@echo off\r\n{}\r\n", script.replace("\r\n", "\n").replace('\n', "\r\n")),
            Kind::Posix | Kind::Other => script.to_string(),
        }
    }

    /// The path of the script in the form this shell wants.
    pub fn script_path(&self, path: &str, os: Os) -> String {
        if os == Os::Windows && self.kind == Kind::Posix { path.replace('\\', "/") } else { path.to_string() }
    }
}

/// Resolves `shell:` (or its absence) into a command line. `find` returns
/// the path of a program, or `None` when it is not installed.
pub fn resolve(
    shell: Option<&str>,
    os: Os,
    find: &dyn Fn(&str) -> Option<String>,
) -> Result<ShellSpec, String> {
    let need = |name: &str| {
        find(name).ok_or_else(|| format!("the step needs '{name}', which is not installed here"))
    };
    let strings = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let posix = |program: String, args: &[&str]| ShellSpec {
        argv: std::iter::once(program).chain(strings(args)).collect(),
        raw_tail: None,
        extension: ".sh",
        bom: false,
        kind: Kind::Posix,
    };
    let powershell = |program: String, bom: bool| ShellSpec {
        argv: vec![
            program,
            "-NoLogo".into(),
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-command".into(),
            ". '{0}'".into(),
        ],
        raw_tail: None,
        extension: ".ps1",
        bom,
        kind: Kind::PowerShell,
    };

    let shell = shell.map(str::trim).filter(|s| !s.is_empty());
    Ok(match shell {
        None if os == Os::Windows => match find("pwsh") {
            Some(pwsh) => powershell(pwsh, false),
            None => powershell(need("powershell")?, true),
        },
        None => match find("bash") {
            Some(bash) => posix(bash, &["-e", "{0}"]),
            None => posix(need("sh")?, &["-e", "{0}"]),
        },
        Some("bash") => posix(need("bash")?, &["--noprofile", "--norc", "-eo", "pipefail", "{0}"]),
        Some("sh") => posix(need("sh")?, &["-e", "{0}"]),
        Some("pwsh") => powershell(need("pwsh")?, false),
        Some("powershell") => powershell(need("powershell")?, true),
        Some("cmd") => {
            if os != Os::Windows {
                return Err("'shell: cmd' only exists on Windows".to_string());
            }
            ShellSpec {
                argv: vec![need("cmd")?],
                raw_tail: Some("/D /E:ON /V:OFF /S /C \"CALL \"{0}\"\"".to_string()),
                extension: ".cmd",
                bom: false,
                kind: Kind::Cmd,
            }
        }
        Some("python") => ShellSpec {
            argv: vec![
                find("python")
                    .or_else(|| find("python3"))
                    .ok_or("the step needs 'python', which is not installed here")?,
                "{0}".into(),
            ],
            raw_tail: None,
            extension: ".py",
            bom: false,
            kind: Kind::Other,
        },
        Some(custom) => {
            let mut parts = custom.split_whitespace();
            let program = parts.next().unwrap_or_default();
            let mut argv = vec![need(program)?];
            argv.extend(parts.map(str::to_string));
            if !argv.iter().any(|a| a.contains("{0}")) {
                return Err(format!("custom shell '{custom}' must contain '{{0}}' for the script file"));
            }
            ShellSpec { argv, raw_tail: None, extension: "", bom: false, kind: Kind::Other }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(name: &str) -> Option<String> {
        Some(format!("/bin/{name}"))
    }

    fn none(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn defaults_follow_the_os() {
        let linux = resolve(None, Os::Linux, &all).unwrap();
        assert_eq!(linux.argv, ["/bin/bash", "-e", "{0}"]);
        assert_eq!(linux.extension, ".sh");

        let no_bash = resolve(None, Os::Linux, &|n| (n == "sh").then(|| "/bin/sh".to_string())).unwrap();
        assert_eq!(no_bash.argv, ["/bin/sh", "-e", "{0}"]);

        let windows = resolve(None, Os::Windows, &all).unwrap();
        assert_eq!(windows.argv[0], "/bin/pwsh");
        assert_eq!(windows.argv.last().unwrap(), ". '{0}'");
        assert!(!windows.bom);

        let old = resolve(None, Os::Windows, &|n| (n == "powershell").then(|| "ps".to_string())).unwrap();
        assert!(old.bom);
    }

    #[test]
    fn explicit_shells() {
        let bash = resolve(Some("bash"), Os::Linux, &all).unwrap();
        assert_eq!(bash.argv, ["/bin/bash", "--noprofile", "--norc", "-eo", "pipefail", "{0}"]);
        assert_eq!(resolve(Some("python"), Os::Linux, &all).unwrap().extension, ".py");
        let cmd = resolve(Some("cmd"), Os::Windows, &all).unwrap();
        assert!(cmd.raw_tail.unwrap().contains("CALL"));
        assert!(resolve(Some("cmd"), Os::Linux, &all).is_err());
        assert_eq!(resolve(Some("perl -w {0}"), Os::Linux, &all).unwrap().argv, ["/bin/perl", "-w", "{0}"]);
        assert!(resolve(Some("perl"), Os::Linux, &all).is_err());
        assert!(resolve(Some("bash"), Os::Linux, &none).unwrap_err().contains("not installed"));
    }

    #[test]
    fn wrapping() {
        let pwsh = resolve(Some("pwsh"), Os::Windows, &all).unwrap();
        let wrapped = pwsh.wrap("Write-Host hi");
        assert!(wrapped.starts_with("$ErrorActionPreference = 'stop'\nWrite-Host hi\n"));
        assert!(wrapped.contains("exit $LASTEXITCODE"));
        let cmd = resolve(Some("cmd"), Os::Windows, &all).unwrap();
        assert_eq!(cmd.wrap("echo a\necho b"), "@echo off\r\necho a\r\necho b\r\n");
        let bash = resolve(Some("bash"), Os::Windows, &all).unwrap();
        assert_eq!(bash.wrap("echo a"), "echo a");
        assert_eq!(bash.script_path("C:\\t\\x.sh", Os::Windows), "C:/t/x.sh");
        assert_eq!(pwsh.script_path("C:\\t\\x.ps1", Os::Windows), "C:\\t\\x.ps1");
    }
}
