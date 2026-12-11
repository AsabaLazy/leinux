use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstalledApp {
    pub name: String,
    pub exec_name: String,
    pub icon: String,
    pub is_game: bool,
}

const EXEC_WRAPPERS: [&str; 12] = [
    "env",
    "gamemoderun",
    "mangohud",
    "prime-run",
    "optirun",
    "primusrun",
    "lgd",
    "leinux",
    "firejail",
    "nohup",
    "nice",
    "ionice",
];

const INTERPRETER_BINS: [&str; 10] = [
    "sh",
    "bash",
    "dash",
    "zsh",
    "fish",
    "env",
    "python",
    "python3",
    "busybox",
    "flatpak",
];

fn split_exec_tokens(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            Some(q) => {
                if ch == '\\' && q == '"' {
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    }
                } else if ch == q {
                    quote = None;
                } else {
                    cur.push(ch);
                }
            }
            None => match ch {
                '\'' | '"' => quote = Some(ch),
                '\\' => {
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    }
                }
                c if c.is_whitespace() => {
                    if !cur.is_empty() {
                        tokens.push(std::mem::take(&mut cur));
                    }
                }
                c => cur.push(c),
            },
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn basename_of(token: &str) -> Option<&str> {
    let clean = token.trim().trim_matches(['"', '\'']);
    if clean.is_empty() {
        return None;
    }
    let base = clean.rsplit(['/', '\\']).next().unwrap_or(clean).trim();
    (!base.is_empty()).then_some(base)
}

fn find_in_path(cmd: &str) -> Option<PathBuf> {
    if cmd.contains('/') {
        let p = PathBuf::from(cmd);
        return p.is_file().then_some(p);
    }
    let path_var = env::var_os("PATH")?;
    env::split_paths(&path_var)
        .map(|dir| dir.join(cmd))
        .find(|cand| cand.is_file())
}

fn extract_shell_exec_target(script_path: &Path, text: &str) -> Option<PathBuf> {
    let here = script_path.parent()?;
    let mut last_target = None;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(rest) = line.strip_prefix("exec ") else { continue };
        let tokens = split_exec_tokens(rest);
        let mut idx = 0;
        while idx < tokens.len() {
            let tok = tokens[idx].as_str();
            if tok == "-a" {
                idx += 2;
                continue;
            }
            if tok == "-c" || tok == "-l" || tok == "--" {
                idx += 1;
                continue;
            }
            if tok.starts_with('<') || tok.starts_with('>') || tok.starts_with("2>") {
                break;
            }
            let expanded = tok
                .replace("$HERE", &here.to_string_lossy())
                .replace("${HERE}", &here.to_string_lossy());
            if expanded.contains('$') || expanded.starts_with('-') {
                break;
            }
            if let Some(found) = find_in_path(&expanded) {
                last_target = Some(found);
            }
            break;
        }
    }
    last_target
}

fn resolve_wrapper_exec_name(raw_cmd: &str) -> Option<String> {
    let fallback = basename_of(raw_cmd)?.to_string();
    let Some(mut path) = find_in_path(raw_cmd) else {
        return Some(fallback);
    };

    for _ in 0..3 {
        if let Ok(canon) = fs::canonicalize(&path) {
            let canon_base = canon.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if !canon_base.is_empty()
                && !INTERPRETER_BINS.iter().any(|b| canon_base.eq_ignore_ascii_case(b))
            {
                path = canon;
            }
        }
        let Ok(meta) = fs::metadata(&path) else { break };
        if meta.len() > 16 * 1024 {
            break;
        }
        let Ok(bytes) = fs::read(&path) else { break };
        if !bytes.starts_with(b"#!") {
            break;
        }
        let text = String::from_utf8_lossy(&bytes);
        let Some(next) = extract_shell_exec_target(&path, &text) else {
            break;
        };
        if next == path {
            break;
        }
        path = next;
    }

    path.file_name()
        .and_then(|s| s.to_str())
        .map(str::to_string)
        .or(Some(fallback))
}

pub fn parse_desktop_exec(exec_line: &str) -> Option<String> {
    let tokens: Vec<String> = split_exec_tokens(exec_line)
        .into_iter()
        .filter(|t| !(t.starts_with('%') && t.len() == 2))
        .collect();
    if tokens.is_empty() {
        return None;
    }

    let mut idx = 0;
    while idx < tokens.len() {
        let tok = tokens[idx].as_str();
        if tok.contains('=') && !tok.starts_with('/') && !tok.starts_with('-') {
            idx += 1;
            continue;
        }
        let base = basename_of(tok).unwrap_or("");
        if EXEC_WRAPPERS.iter().any(|w| base.eq_ignore_ascii_case(w)) {
            idx += 1;
            continue;
        }
        break;
    }

    let cmd = tokens.get(idx)?;
    let base = basename_of(cmd)?;

    if base.eq_ignore_ascii_case("flatpak") {
        let after_run = tokens
            .iter()
            .skip(idx + 1)
            .skip_while(|t| *t != "run")
            .skip(1);
        for tok in after_run {
            if !tok.starts_with('-') && tok.contains('.') {
                return Some(tok.clone());
            }
        }
        return None;
    }

    let resolved = resolve_wrapper_exec_name(cmd)?;
    if matches!(resolved.to_ascii_lowercase().as_str(), "leinux" | "lgd") {
        return None;
    }
    Some(resolved)
}

fn parse_desktop_file(path: &Path) -> Option<InstalledApp> {
    let content = fs::read_to_string(path).ok()?;
    let mut in_main_section = false;
    let mut app_type = String::new();
    let mut name_default = String::new();
    let mut name_zh = String::new();
    let mut name_zh_cn = String::new();
    let mut exec_line = String::new();
    let mut icon = String::new();
    let mut categories = String::new();
    let mut no_display = false;
    let mut hidden = false;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            if in_main_section {
                break;
            }
            in_main_section = line == "[Desktop Entry]";
            continue;
        }
        if !in_main_section {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        let key = k.trim();
        let val = v.trim();
        match key {
            "Type" => app_type = val.to_string(),
            "Name" => name_default = val.to_string(),
            "Name[zh_CN]" => name_zh_cn = val.to_string(),
            "Name[zh]" => name_zh = val.to_string(),
            "Exec" => exec_line = val.to_string(),
            "Icon" => icon = val.to_string(),
            "Categories" => categories = val.to_string(),
            "NoDisplay" => no_display = val.eq_ignore_ascii_case("true"),
            "Hidden" => hidden = val.eq_ignore_ascii_case("true"),
            _ => {}
        }
    }

    if app_type != "Application" || no_display || hidden || exec_line.is_empty() {
        return None;
    }
    let name = if !name_zh_cn.is_empty() {
        name_zh_cn
    } else if !name_zh.is_empty() {
        name_zh
    } else {
        name_default
    };
    if name.is_empty() {
        return None;
    }
    let exec_name = parse_desktop_exec(&exec_line)?;
    let is_game = categories
        .split(';')
        .any(|c| c.trim().eq_ignore_ascii_case("Game"));

    Some(InstalledApp {
        name,
        exec_name,
        icon: if icon.is_empty() {
            "application-x-executable-symbolic".to_string()
        } else {
            icon
        },
        is_game,
    })
}

fn desktop_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(xdg) = env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(xdg).join("applications"));
    } else if let Some(home) = env::var_os("HOME").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(home).join(".local/share/applications"));
    }
    if let Some(home) = env::var_os("HOME").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(home).join(".local/share/flatpak/exports/share/applications"));
    }
    dirs.push(PathBuf::from("/usr/local/share/applications"));
    dirs.push(PathBuf::from("/usr/share/applications"));
    dirs.push(PathBuf::from("/var/lib/flatpak/exports/share/applications"));

    let mut seen = HashSet::new();
    dirs.into_iter().filter(|d| seen.insert(d.clone())).collect()
}

pub fn scan_installed_desktop_apps() -> Vec<InstalledApp> {
    let mut by_exec: BTreeMap<String, InstalledApp> = BTreeMap::new();
    for dir in desktop_dirs() {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("desktop") {
                continue;
            }
            let Some(app) = parse_desktop_file(&path) else { continue };
            let key = app.exec_name.to_ascii_lowercase();
            by_exec.entry(key).or_insert(app);
        }
    }

    let mut list: Vec<InstalledApp> = by_exec.into_values().collect();
    list.sort_by(|a, b| {
        b.is_game
            .cmp(&a.is_game)
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });
    list
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_desktop_exec() {
        assert_eq!(parse_desktop_exec("cordial-shell %u").as_deref(), Some("cordial-shell"));
        assert_eq!(
            parse_desktop_exec("env FOO=1 gamemoderun \"/opt/mygame/game-bin\" %F").as_deref(),
            Some("game-bin")
        );
        assert_eq!(
            parse_desktop_exec("/usr/bin/flatpak run --branch=stable --arch=x86_64 org.vinegarhq.Sober @@u %u @@")
                .as_deref(),
            Some("org.vinegarhq.Sober")
        );
        assert_eq!(parse_desktop_exec("/usr/bin/leinux"), None);
    }
}
