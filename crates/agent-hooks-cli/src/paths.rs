//! Shared path-expansion helpers for manifest op paths and hook commands.
//!
//! Single definition site for `expand_tilde` / `expand_env_vars` /
//! `expand_op_path`, consumed by the install / status / uninstall commands.

use std::path::{Path, PathBuf};

/// Expand a leading `~/` (or bare `~`) via `HOME`, falling back to
/// `USERPROFILE`. Anything else passes through untouched.
pub fn expand_tilde(p: &str) -> PathBuf {
    if let Some(stripped) = p.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(stripped);
        }
        if let Ok(home) = std::env::var("USERPROFILE") {
            return PathBuf::from(home).join(stripped);
        }
    } else if p == "~" {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home);
        }
        if let Ok(home) = std::env::var("USERPROFILE") {
            return PathBuf::from(home);
        }
    }
    PathBuf::from(p)
}

/// Expand `$VAR` / `${VAR}` references, leaving unknown vars literal.
pub fn expand_env_vars(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        let braced = chars.peek() == Some(&'{');
        if braced {
            chars.next();
        }
        let mut name = String::new();
        while let Some(&nc) = chars.peek() {
            if nc.is_ascii_alphanumeric() || nc == '_' {
                name.push(nc);
                chars.next();
            } else {
                break;
            }
        }
        if braced {
            if chars.peek() == Some(&'}') {
                chars.next();
            } else {
                // Not a valid ${...} — emit literally.
                out.push('$');
                out.push('{');
                out.push_str(&name);
                continue;
            }
        }
        if name.is_empty() {
            out.push('$');
            continue;
        }
        match std::env::var(&name) {
            Ok(v) => out.push_str(&v),
            Err(_) => {
                out.push('$');
                if braced {
                    out.push('{');
                    out.push_str(&name);
                    out.push('}');
                } else {
                    out.push_str(&name);
                }
            }
        }
    }
    out
}

/// Expand an op path: `$XDG_DATA_HOME` (fallback `~/.local/share`), other
/// `$VAR`s, then `~`.
pub fn expand_op_path(raw: &str) -> PathBuf {
    let mut s = raw.to_string();
    if s.contains("$XDG_DATA_HOME") {
        let xdg = std::env::var("XDG_DATA_HOME")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| expand_tilde("~/.local/share").display().to_string());
        s = s.replace("$XDG_DATA_HOME", &xdg);
    }
    expand_tilde(&expand_env_vars(&s))
}

/// `PATH` entries followed by standard user-installed CLI directories that GUI
/// apps often omit (`.local/bin`, `.bun/bin`, `.cargo/bin`, `Library/pnpm`,
/// Homebrew, and Windows WinGet/npm/local app shims).
pub fn user_cli_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    let mut push_unique = |dir: PathBuf| {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    };
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        let home = PathBuf::from(home);
        // Where installers and Node version managers put CLIs; a GUI app's PATH
        // has none of these.
        for rel in [
            ".local/bin",
            ".bun/bin",
            ".cargo/bin",
            "Library/pnpm",
            ".local/share/pnpm",
            ".opencode/bin",
            ".claude/local",
            ".npm-global/bin",
            ".volta/bin",
            ".asdf/shims",
            ".local/share/mise/shims",
            ".local/share/fnm/aliases/default/bin",
            "Library/Application Support/fnm/aliases/default/bin",
        ] {
            push_unique(home.join(rel));
        }
        if let Ok(versions) = std::fs::read_dir(home.join(".nvm/versions/node")) {
            for version in versions.flatten() {
                push_unique(version.path().join("bin"));
            }
        }
    }
    #[cfg(windows)]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let local = PathBuf::from(local);
            for rel in [
                r"Microsoft\WinGet\Links",
                r"agy\bin",
                "cursor-agent",
                r"Programs\cursor\resources\app\bin",
                r"Programs\Microsoft VS Code\bin",
            ] {
                push_unique(local.join(rel));
            }
        }
        if let Some(roaming) = std::env::var_os("APPDATA") {
            push_unique(PathBuf::from(roaming).join("npm"));
        }
    }
    #[cfg(not(windows))]
    for sys_dir in ["/opt/homebrew/bin", "/usr/local/bin"] {
        push_unique(PathBuf::from(sys_dir));
    }
    dirs
}

/// Joined `PATH` value including [`user_cli_dirs`].
pub fn user_cli_path_env() -> std::ffi::OsString {
    std::env::join_paths(user_cli_dirs()).unwrap_or_default()
}

/// True when `name` is an installed CLI in any of [`user_cli_dirs`].
pub fn has_user_cli(name: &str) -> bool {
    // `cmd.exe` is Windows' shell, not Command Code: nothing under SystemRoot is an agent.
    #[cfg(windows)]
    let system = std::env::var("SystemRoot")
        .unwrap_or_else(|_| r"C:\Windows".to_string())
        .to_lowercase();
    user_cli_dirs().iter().any(|dir| {
        #[cfg(windows)]
        if dir.to_string_lossy().to_lowercase().starts_with(&system) {
            return false;
        }
        binary_in_dir(dir, name).is_some()
    })
}

/// The executable `name` in `dir`, trying Windows' script and exe extensions.
pub fn binary_in_dir(dir: &Path, name: &str) -> Option<PathBuf> {
    let cand = dir.join(name);
    if is_executable_file(&cand) {
        return Some(cand);
    }
    #[cfg(windows)]
    {
        for ext in [".exe", ".cmd", ".bat", ".ps1"] {
            let with_ext = dir.join(format!("{name}{ext}"));
            if with_ext.is_file() {
                return Some(with_ext);
            }
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.is_file()
            && std::fs::metadata(path)
                .map(|m| m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}
