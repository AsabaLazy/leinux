use crate::types::{normalize_target_apps, IniValues, RunningAppInfo, LEIGOD_DIR};
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::env;
use std::fs;
use std::io::Write;
use std::net::{SocketAddr, UdpSocket};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const BYPASS_DNS_KEYWORDS: [&str; 9] = [
    "google", "gstatic", "youtube", "1e100", "ggpht", "anthropic", "claude", "openai", "github",
];

const GAME_CGROUP_NAME: &str = "leinux-games";
const GAME_CGROUP_DIR: &str = "/sys/fs/cgroup/leinux-games";
const TUN_TARGET_MTU: u32 = 1380;

const PROTECTED_BINS: [&str; 5] = [
    "leinux",
    "lgd",
    "acc-gw.router.amd64",
    "acc_upgrade_monitor",
    "steamdeck_acc_monitor.sh",
];

const WRAPPER_BINS: [&str; 22] = [
    "sh",
    "bash",
    "dash",
    "zsh",
    "fish",
    "env",
    "python",
    "python3",
    "java",
    "javaw",
    "node",
    "deno",
    "wine",
    "wine64",
    "wine-preloader",
    "wine64-preloader",
    "wineserver",
    "pressure-vessel-wrap",
    "bwrap",
    "flatpak",
    "gamemoderun",
    "mangohud",
];

const IGNORED_SESSION_DAEMONS: [&str; 44] = [
    "systemd",
    "sd-pam",
    "dbus-daemon",
    "dbus-broker",
    "dbus-broker-launch",
    "pipewire",
    "pipewire-pulse",
    "wireplumber",
    "gvfsd",
    "gvfsd-fuse",
    "gvfsd-metadata",
    "gvfsd-trash",
    "gvfs-udisks2-volume-monitor",
    "gvfs-mtp-volume-monitor",
    "gvfs-gphoto2-volume-monitor",
    "gvfs-afc-volume-monitor",
    "gvfs-goa-volume-monitor",
    "at-spi-bus-launcher",
    "at-spi2-registryd",
    "xdg-desktop-portal",
    "xdg-desktop-portal-gtk",
    "xdg-desktop-portal-gnome",
    "xdg-desktop-portal-hyprland",
    "xdg-desktop-portal-wlr",
    "xdg-document-portal",
    "xdg-permission-store",
    "dconf-service",
    "gnome-keyring-daemon",
    "ssh-agent",
    "gpg-agent",
    "keyboxd",
    "dirmngr",
    "ibus-daemon",
    "ibus-engine-simple",
    "ibus-extension-gtk3",
    "ibus-portal",
    "ibus-x11",
    "fcitx5",
    "fusermount3",
    "bwrap",
    "chrome_crashpad_handler",
    "crashpad_handler",
    "xdg-dbus-proxy",
    "polkit-gnome-authentication-agent-1",
];

static STOP_ENFORCED: AtomicBool = AtomicBool::new(false);
static SCOPED_CLI_ACTIVE: AtomicBool = AtomicBool::new(false);
static SCOPED_APPS_ACTIVE: AtomicBool = AtomicBool::new(false);
static FW_VERIFIED_CLEAN: AtomicBool = AtomicBool::new(false);
static CACHED_PLUGIN_PID: AtomicU32 = AtomicU32::new(0);

struct GatewayCache {
    ts: Option<Instant>,
    ip: String,
}

fn gw_cache() -> &'static Mutex<GatewayCache> {
    static GW: OnceLock<Mutex<GatewayCache>> = OnceLock::new();
    GW.get_or_init(|| Mutex::new(GatewayCache { ts: None, ip: String::new() }))
}

pub fn set_stop_enforced(enforced: bool) {
    STOP_ENFORCED.store(enforced, Ordering::SeqCst);
    FW_VERIFIED_CLEAN.store(false, Ordering::SeqCst);
}

pub fn is_stop_enforced() -> bool {
    STOP_ENFORCED.load(Ordering::SeqCst)
}

pub fn set_scoped_mode(scoped: bool) {
    SCOPED_CLI_ACTIVE.store(scoped, Ordering::SeqCst);
    if !scoped {
        SCOPED_APPS_ACTIVE.store(false, Ordering::SeqCst);
        if let Ok(mut roots) = scoped_roots().lock() {
            roots.clear();
        }
        if let Ok(mut apps) = scoped_target_apps().lock() {
            apps.clear();
        }
        if let Ok(mut owned) = app_owned_pids().lock() {
            owned.clear();
        }
        restore_all_cgroup_procs();
    }
    FW_VERIFIED_CLEAN.store(false, Ordering::SeqCst);
}

pub fn is_scoped_mode() -> bool {
    SCOPED_CLI_ACTIVE.load(Ordering::SeqCst) || SCOPED_APPS_ACTIVE.load(Ordering::SeqCst)
}

pub fn is_cli_scoped_active() -> bool {
    SCOPED_CLI_ACTIVE.load(Ordering::SeqCst)
}

pub fn is_apps_scoped_active() -> bool {
    SCOPED_APPS_ACTIVE.load(Ordering::SeqCst)
}

pub fn active_scope_mode() -> &'static str {
    if is_apps_scoped_active() {
        "apps"
    } else if is_cli_scoped_active() {
        "cli"
    } else {
        "global"
    }
}

fn scoped_roots() -> &'static Mutex<BTreeSet<u32>> {
    static ROOTS: OnceLock<Mutex<BTreeSet<u32>>> = OnceLock::new();
    ROOTS.get_or_init(|| Mutex::new(BTreeSet::new()))
}

fn scoped_target_apps() -> &'static Mutex<Vec<String>> {
    static APPS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    APPS.get_or_init(|| Mutex::new(Vec::new()))
}

fn original_cgroups() -> &'static Mutex<HashMap<u32, String>> {
    static ORIG: OnceLock<Mutex<HashMap<u32, String>>> = OnceLock::new();
    ORIG.get_or_init(|| Mutex::new(HashMap::new()))
}

fn app_owned_pids() -> &'static Mutex<HashMap<u32, String>> {
    static OWNED: OnceLock<Mutex<HashMap<u32, String>>> = OnceLock::new();
    OWNED.get_or_init(|| Mutex::new(HashMap::new()))
}

fn last_cgroup_sync() -> &'static Mutex<Option<Instant>> {
    static LAST: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
    LAST.get_or_init(|| Mutex::new(None))
}

fn last_fw_check() -> &'static Mutex<Option<Instant>> {
    static LAST: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
    LAST.get_or_init(|| Mutex::new(None))
}

struct IniCache {
    sig: ((u64, u64), (u64, u64)),
    val: IniValues,
}

fn ini_cache() -> &'static Mutex<Option<IniCache>> {
    static CACHE: OnceLock<Mutex<Option<IniCache>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn path_sig(path: &Path) -> (u64, u64) {
    fs::metadata(path)
        .map(|m| (m.mtime_nsec() as u64, m.len()))
        .unwrap_or((0, 0))
}

pub fn unregister_scoped_root_pid(pid: u32) {
    if let Ok(mut roots) = scoped_roots().lock() {
        roots.remove(&pid);
        roots.retain(|&p| Path::new(&format!("/proc/{p}")).exists());
        if roots.is_empty() && is_apps_scoped_active() {
            SCOPED_CLI_ACTIVE.store(false, Ordering::SeqCst);
        }
    }
}

fn parse_cgroup_v2_path(content: &str) -> Option<String> {
    content.lines().find_map(|line| {
        let rest = line.strip_prefix("0::")?;
        let trimmed = rest.trim().trim_start_matches('/');
        (!trimmed.is_empty() && trimmed != GAME_CGROUP_NAME).then(|| trimmed.to_string())
    })
}

fn read_pid_uid(pid: u32) -> Option<u32> {
    fs::metadata(format!("/proc/{pid}")).ok().map(|m| m.uid())
}

fn move_pid_to_game_cgroup(pid: u32) -> Result<(), String> {
    if !Path::new(&format!("/proc/{pid}")).exists() {
        return Err(format!("目标进程 {pid} 不存在"));
    }
    fs::create_dir_all(GAME_CGROUP_DIR)
        .map_err(|e| format!("无法创建游戏 cgroup ({GAME_CGROUP_DIR}): {e}"))?;
    if let Ok(cg) = fs::read_to_string(format!("/proc/{pid}/cgroup")) {
        if let Some(orig) = parse_cgroup_v2_path(&cg) {
            if let Ok(mut map) = original_cgroups().lock() {
                map.entry(pid).or_insert(orig);
            }
        }
    }
    fs::write(Path::new(GAME_CGROUP_DIR).join("cgroup.procs"), format!("{pid}\n"))
        .map_err(|e| format!("无法将进程 {pid} 移入游戏 cgroup: {e}"))
}

fn restore_pid_cgroup(pid: u32) {
    let orig = original_cgroups().lock().ok().and_then(|mut m| m.remove(&pid));
    if !Path::new(&format!("/proc/{pid}")).exists() {
        return;
    }
    if let Some(rel) = orig {
        let target = Path::new("/sys/fs/cgroup").join(rel).join("cgroup.procs");
        if target.exists() && fs::write(&target, format!("{pid}\n")).is_ok() {
            return;
        }
    }
    if let Some(uid) = read_pid_uid(pid) {
        for fallback in [
            format!("/sys/fs/cgroup/user.slice/user-{uid}.slice/cgroup.procs"),
            "/sys/fs/cgroup/user.slice/cgroup.procs".to_string(),
        ] {
            let p = Path::new(&fallback);
            if p.exists() && fs::write(p, format!("{pid}\n")).is_ok() {
                return;
            }
        }
    }
}

pub fn restore_all_cgroup_procs() {
    let Ok(text) = fs::read_to_string(Path::new(GAME_CGROUP_DIR).join("cgroup.procs")) else {
        return;
    };
    let pids: Vec<u32> = text
        .lines()
        .filter_map(|l| l.trim().parse::<u32>().ok())
        .collect();
    for pid in pids {
        restore_pid_cgroup(pid);
    }
    if let Ok(mut map) = original_cgroups().lock() {
        map.retain(|&p, _| Path::new(&format!("/proc/{p}")).exists());
    }
}

pub fn attach_pid_to_game_cgroup(pid: u32) -> Result<(), String> {
    move_pid_to_game_cgroup(pid)?;
    if let Ok(mut roots) = scoped_roots().lock() {
        roots.retain(|&p| Path::new(&format!("/proc/{p}")).exists());
        roots.insert(pid);
    }
    SCOPED_CLI_ACTIVE.store(true, Ordering::SeqCst);
    FW_VERIFIED_CLEAN.store(false, Ordering::SeqCst);
    Ok(())
}

pub fn set_apps_scoped_mode(active: bool, targets: &[String]) -> usize {
    let normalized = if active { normalize_target_apps(targets) } else { Vec::new() };
    if let Ok(mut apps) = scoped_target_apps().lock() {
        *apps = normalized;
    }
    SCOPED_APPS_ACTIVE.store(active, Ordering::SeqCst);
    FW_VERIFIED_CLEAN.store(false, Ordering::SeqCst);
    if active {
        let _ = fs::create_dir_all(GAME_CGROUP_DIR);
    }
    sync_game_cgroup_procs()
}

fn path_basename(raw: &str) -> Option<&str> {
    let trimmed = raw.trim().trim_matches(['"', '\'']);
    if trimmed.is_empty() {
        return None;
    }
    let clean = trimmed.strip_suffix(" (deleted)").unwrap_or(trimmed);
    let base = clean.rsplit(['/', '\\']).next().unwrap_or(clean).trim();
    (!base.is_empty()).then_some(base)
}

#[derive(Clone, Debug)]
struct ProcMeta {
    pid: u32,
    ppid: u32,
    uid: u32,
    comm: String,
    exe_path: String,
    exe_name: String,
    argv: Vec<String>,
    cgroup_path: String,
}

fn is_protected_process(meta: &ProcMeta) -> bool {
    if meta.pid <= 2 || meta.ppid == 2 || meta.uid == 0 {
        return true;
    }
    PROTECTED_BINS
        .iter()
        .any(|b| meta.exe_name.eq_ignore_ascii_case(b) || meta.comm.eq_ignore_ascii_case(b))
}

fn proc_matches_target(meta: &ProcMeta, target: &str) -> bool {
    let target = target.trim();
    if target.is_empty() || is_protected_process(meta) {
        return false;
    }
    if target.contains('/') {
        return meta.exe_path.eq_ignore_ascii_case(target)
            || meta.argv.first().is_some_and(|a| a.eq_ignore_ascii_case(target));
    }
    if !meta.exe_name.is_empty() && meta.exe_name.eq_ignore_ascii_case(target) {
        return true;
    }
    if !meta.comm.is_empty() && meta.comm.eq_ignore_ascii_case(target) {
        return true;
    }
    if meta
        .argv
        .first()
        .and_then(|a| path_basename(a))
        .is_some_and(|b| b.eq_ignore_ascii_case(target))
    {
        return true;
    }
    if target.len() > 15 && meta.comm.len() == 15 {
        let prefix: String = target.chars().take(15).collect();
        if meta.comm.eq_ignore_ascii_case(&prefix)
            && meta
                .argv
                .first()
                .and_then(|a| path_basename(a))
                .is_some_and(|b| b.eq_ignore_ascii_case(target))
        {
            return true;
        }
    }
    let is_wrapper = WRAPPER_BINS
        .iter()
        .any(|w| meta.exe_name.eq_ignore_ascii_case(w) || meta.comm.eq_ignore_ascii_case(w));
    if is_wrapper
        && meta
            .argv
            .iter()
            .skip(1)
            .filter(|a| !a.starts_with('-'))
            .filter_map(|a| path_basename(a))
            .any(|b| b.eq_ignore_ascii_case(target))
    {
        return true;
    }
    if target.contains('.') && !target.to_ascii_lowercase().ends_with(".exe") {
        let marker = format!("app-flatpak-{}-", target.to_ascii_lowercase());
        if meta.cgroup_path.to_ascii_lowercase().contains(&marker) {
            return true;
        }
    }
    false
}

fn read_proc_table(need_cgroup: bool, need_children: bool) -> (Vec<ProcMeta>, HashMap<u32, Vec<u32>>) {
    let mut metas = Vec::new();
    let mut children_map: HashMap<u32, Vec<u32>> = HashMap::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return (metas, children_map);
    };

    for entry in entries.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if pid <= 2 {
            continue;
        }
        let Ok(dir_meta) = entry.metadata() else { continue };
        let uid = dir_meta.uid();
        if uid == 0 {
            continue;
        }
        let pdir = entry.path();
        let cmd_bytes = fs::read(pdir.join("cmdline")).unwrap_or_default();
        if cmd_bytes.is_empty() {
            continue;
        }

        let (comm, ppid) = if need_children {
            let Ok(stat) = fs::read_to_string(pdir.join("stat")) else { continue };
            let Some((before_comm, after_comm)) = stat.rsplit_once(')') else { continue };
            let comm = before_comm
                .split_once('(')
                .map(|(_, c)| c.to_string())
                .unwrap_or_default();
            let ppid = after_comm
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0);
            if ppid > 1 {
                children_map.entry(ppid).or_default().push(pid);
            }
            (comm, ppid)
        } else {
            (String::new(), 0)
        };

        let argv: Vec<String> = cmd_bytes
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        let exe_raw = fs::read_link(pdir.join("exe"))
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let exe_path = exe_raw.strip_suffix(" (deleted)").unwrap_or(&exe_raw).to_string();
        let exe_name = path_basename(&exe_path).unwrap_or("").to_string();
        let comm = if comm.is_empty() && exe_name.is_empty() {
            fs::read_to_string(pdir.join("comm"))
                .map(|s| s.trim().to_string())
                .unwrap_or_default()
        } else {
            comm
        };
        let cgroup_path = if need_cgroup {
            fs::read_to_string(pdir.join("cgroup")).unwrap_or_default()
        } else {
            String::new()
        };

        metas.push(ProcMeta {
            pid,
            ppid,
            uid,
            comm,
            exe_path,
            exe_name,
            argv,
            cgroup_path,
        });
    }
    (metas, children_map)
}

fn read_game_cgroup_pids() -> BTreeSet<u32> {
    fs::read_to_string(Path::new(GAME_CGROUP_DIR).join("cgroup.procs"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.trim().parse::<u32>().ok())
        .collect()
}

pub fn sync_game_cgroup_procs() -> usize {
    let in_cg = read_game_cgroup_pids();
    let cli_active = is_cli_scoped_active();
    let apps_active = is_apps_scoped_active();

    if !cli_active && !apps_active {
        if !in_cg.is_empty() {
            for pid in in_cg {
                restore_pid_cgroup(pid);
            }
        }
        if let Ok(mut owned) = app_owned_pids().lock() {
            owned.clear();
        }
        return 0;
    }

    let targets: Vec<String> = if apps_active {
        scoped_target_apps().lock().map(|g| g.clone()).unwrap_or_default()
    } else {
        Vec::new()
    };
    let active_target_keys: HashSet<String> = targets.iter().map(|t| t.to_ascii_lowercase()).collect();
    let need_cgroup = targets
        .iter()
        .any(|t| t.contains('.') && !t.to_ascii_lowercase().ends_with(".exe"));

    let (metas, children_map) = read_proc_table(need_cgroup, true);
    let mut desired: BTreeSet<u32> = BTreeSet::new();
    let mut new_owned: HashMap<u32, String> = HashMap::new();

    if let Ok(prev_owned) = app_owned_pids().lock() {
        for (&pid, owner) in prev_owned.iter() {
            if active_target_keys.contains(owner) && Path::new(&format!("/proc/{pid}")).exists() {
                desired.insert(pid);
                new_owned.insert(pid, owner.clone());
            }
        }
    }

    if cli_active {
        let prev_owned_keys: HashSet<u32> = app_owned_pids()
            .lock()
            .map(|m| m.keys().copied().collect())
            .unwrap_or_default();
        for &pid in &in_cg {
            if !prev_owned_keys.contains(&pid) && Path::new(&format!("/proc/{pid}")).exists() {
                desired.insert(pid);
            }
        }
        if let Ok(mut roots) = scoped_roots().lock() {
            roots.retain(|&p| Path::new(&format!("/proc/{p}")).exists());
            desired.extend(roots.iter().copied());
        }
    }

    if apps_active && !targets.is_empty() {
        for meta in &metas {
            if let Some(matched) = targets.iter().find(|t| proc_matches_target(meta, t)) {
                desired.insert(meta.pid);
                new_owned.insert(meta.pid, matched.to_ascii_lowercase());
            }
        }
    }

    let mut stack: Vec<u32> = desired.iter().copied().collect();
    while let Some(cur) = stack.pop() {
        let owner = new_owned.get(&cur).cloned();
        if let Some(kids) = children_map.get(&cur) {
            for &k in kids {
                if desired.insert(k) {
                    if let Some(ref own) = owner {
                        new_owned.insert(k, own.clone());
                    }
                    stack.push(k);
                }
            }
        }
    }

    if !desired.is_empty() {
        let _ = fs::create_dir_all(GAME_CGROUP_DIR);
        for &pid in &desired {
            if !in_cg.contains(&pid) {
                let _ = move_pid_to_game_cgroup(pid);
            }
        }
    }

    for &pid in &in_cg {
        if !desired.contains(&pid) {
            restore_pid_cgroup(pid);
        }
    }

    if let Ok(mut owned) = app_owned_pids().lock() {
        *owned = new_owned;
    }
    if let Ok(mut orig) = original_cgroups().lock() {
        orig.retain(|&p, _| Path::new(&format!("/proc/{p}")).exists());
    }
    if let Ok(mut ts) = last_cgroup_sync().lock() {
        *ts = Some(Instant::now());
    }

    read_game_cgroup_pids()
        .into_iter()
        .filter(|&p| Path::new(&format!("/proc/{p}")).exists())
        .count()
}

pub fn count_game_cgroup_procs(exclude_pid: Option<u32>) -> usize {
    if is_scoped_mode() {
        let stale = exclude_pid.is_some()
            || last_cgroup_sync()
                .lock()
                .ok()
                .is_none_or(|ts| ts.is_none_or(|t| t.elapsed() >= Duration::from_millis(900)));
        if stale {
            let _ = sync_game_cgroup_procs();
        }
    }
    read_game_cgroup_pids()
        .into_iter()
        .filter(|&p| Some(p) != exclude_pid && Path::new(&format!("/proc/{p}")).exists())
        .count()
}

fn canonical_display_exec(meta: &ProcMeta) -> Option<String> {
    let lower_exe = meta.exe_name.to_ascii_lowercase();
    if matches!(
        lower_exe.as_str(),
        "wine" | "wine64" | "wine-preloader" | "wine64-preloader"
    ) {
        if let Some(win_exe) = meta
            .argv
            .iter()
            .filter_map(|a| path_basename(a))
            .find(|b| b.to_ascii_lowercase().ends_with(".exe"))
        {
            return Some(win_exe.to_string());
        }
    }
    if !meta.exe_name.is_empty() {
        Some(meta.exe_name.clone())
    } else if !meta.comm.is_empty() {
        Some(meta.comm.clone())
    } else {
        None
    }
}

fn is_session_plumbing(lower: &str) -> bool {
    const IGNORED_PREFIXES: [&str; 13] = [
        "gsd-",
        "gnome-session-",
        "gdm-",
        "gcr-",
        "gvfs",
        "ibus-",
        "at-spi",
        "xdg-",
        "evolution-",
        "goa-",
        "kded",
        "systemd-",
        "pipewire",
    ];
    if IGNORED_PREFIXES.iter().any(|p| lower.starts_with(p)) {
        return true;
    }
    IGNORED_SESSION_DAEMONS.contains(&lower)
        || matches!(
            lower,
            "sh" | "bash"
                | "zsh"
                | "fish"
                | "dash"
                | "sleep"
                | "cat"
                | "gnome-shell"
                | "gjs-console"
                | "mutter-x11-frames"
                | "xwayland"
                | "kwin_wayland"
                | "kwin_x11"
                | "plasmashell"
                | "ptyxis-agent"
        )
}

pub fn list_running_user_apps() -> Vec<RunningAppInfo> {
    let in_cg = read_game_cgroup_pids();
    let (metas, _) = read_proc_table(false, false);
    let mut grouped: BTreeMap<String, RunningAppInfo> = BTreeMap::new();

    for meta in metas {
        if meta.uid < 1000 || is_protected_process(&meta) {
            continue;
        }
        let Some(name) = canonical_display_exec(&meta) else { continue };
        let pid_in_cg = in_cg.contains(&meta.pid);
        let lower = name.to_ascii_lowercase();
        if !pid_in_cg && is_session_plumbing(&lower) {
            continue;
        }
        let entry = grouped.entry(lower).or_insert_with(|| RunningAppInfo {
            exec_name: name,
            pid_count: 0,
            in_cgroup: false,
        });
        entry.pid_count += 1;
        if pid_in_cg {
            entry.in_cgroup = true;
        }
    }

    let mut list: Vec<RunningAppInfo> = grouped.into_values().collect();
    list.sort_by(|a, b| {
        b.in_cgroup
            .cmp(&a.in_cgroup)
            .then_with(|| a.exec_name.to_ascii_lowercase().cmp(&b.exec_name.to_ascii_lowercase()))
    });
    list
}

pub fn state_dir() -> PathBuf {
    PathBuf::from(env::var("LEIGOD_STATE_DIR").unwrap_or_else(|_| "/var/lib/leigod".to_string()))
}

pub fn read_json_or_default<T: DeserializeOwned + Default>(path: &Path) -> T {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn write_json_atomic<T: Serialize>(path: &Path, val: &T, pretty: bool, mode: Option<u32>) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let serialized = if pretty {
        serde_json::to_string_pretty(val)
    } else {
        serde_json::to_string(val)
    };
    let Ok(body) = serialized else { return };
    let tmp = path.with_extension("tmp");
    if fs::write(&tmp, body).is_ok() {
        if let Some(m) = mode {
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(m));
        }
        let _ = fs::rename(&tmp, path);
    }
}

pub fn read_device_mac() -> String {
    [PathBuf::from("/sys/class/net/wlan0/address"), state_dir().join("device-mac")]
        .into_iter()
        .find_map(|p| {
            let s = fs::read_to_string(p).ok()?;
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        })
        .unwrap_or_default()
}

pub fn list_tun_interfaces() -> Vec<String> {
    let Ok(entries) = fs::read_dir("/sys/class/net") else {
        return Vec::new();
    };
    let mut tuns: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| name.starts_with("tun_"))
        .collect();
    tuns.sort_by(|a, b| (a != "tun_PC").cmp(&(b != "tun_PC")).then_with(|| a.cmp(b)));
    tuns
}

pub fn has_active_tun() -> bool {
    Path::new("/sys/class/net/tun_PC").exists() || !list_tun_interfaces().is_empty()
}

pub fn read_iface_bytes(iface: &str) -> (u64, u64) {
    let read_stat = |name: &str| -> u64 {
        fs::read_to_string(format!("/sys/class/net/{iface}/statistics/{name}"))
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
    };
    (read_stat("rx_bytes"), read_stat("tx_bytes"))
}

pub fn probe_udp_6066() -> &'static str {
    for path in ["/proc/net/udp", "/proc/net/udp6"] {
        let Ok(text) = fs::read_to_string(path) else { continue };
        let listening = text.lines().skip(1).any(|line| {
            line.split_whitespace()
                .nth(1)
                .and_then(|addr| addr.split(':').nth(1))
                .is_some_and(|port| port.eq_ignore_ascii_case("17b2"))
        });
        if listening {
            return "监听正常 (6066/udp)";
        }
    }
    "未检测到 6066/udp 监听"
}

fn is_plugin_pid(pid: u32) -> bool {
    pid > 0
        && fs::read(format!("/proc/{pid}/cmdline"))
            .is_ok_and(|cmd| cmd.windows(19).any(|w| w == b"acc-gw.router.amd64"))
}

pub fn find_plugin_pid() -> Option<u32> {
    let cached = CACHED_PLUGIN_PID.load(Ordering::Relaxed);
    if is_plugin_pid(cached) {
        return Some(cached);
    }
    let found = fs::read_dir("/proc").ok()?.flatten().find_map(|entry| {
        let pid = entry.file_name().into_string().ok()?.parse::<u32>().ok()?;
        is_plugin_pid(pid).then_some(pid)
    })?;
    CACHED_PLUGIN_PID.store(found, Ordering::Relaxed);
    Some(found)
}

pub fn check_plugin_service() -> (bool, String) {
    if find_plugin_pid().is_some() {
        return (true, "active".to_string());
    }
    match Command::new("systemctl")
        .args(["is-active", crate::CORE_SERVICE])
        .output()
    {
        Ok(out) => {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let ok = out.status.success() || s == "activating";
            (ok, if s.is_empty() { "inactive".to_string() } else { s })
        }
        Err(_) => (false, "unknown".to_string()),
    }
}

pub fn read_ini_values() -> IniValues {
    let base = Path::new(LEIGOD_DIR);
    let ver_path = base.join("config/acc_version.ini");
    let acc_path = base.join("config/accelerator.ini");
    let sig = (path_sig(&ver_path), path_sig(&acc_path));

    if let Ok(guard) = ini_cache().lock() {
        if let Some(cached) = guard.as_ref() {
            if cached.sig == sig {
                return cached.val.clone();
            }
        }
    }

    let mut ini = IniValues::default();

    if let Ok(text) = fs::read_to_string(&ver_path) {
        for (k, v) in text.lines().filter_map(|l| l.trim().split_once('=')) {
            if k.trim().eq_ignore_ascii_case("version") {
                ini.version = v.trim().to_string();
            }
        }
    }
    if let Ok(text) = fs::read_to_string(&acc_path) {
        for (k, v) in text.lines().filter_map(|l| l.trim().split_once('=')) {
            let val = v.trim();
            if val.is_empty() {
                continue;
            }
            match k.trim().to_ascii_lowercase().as_str() {
                "token" | "bind_token" | "rtoken" => ini.rtoken = val.to_string(),
                "user_id" | "userid" => ini.user_id = val.to_string(),
                _ => {}
            }
        }
    }
    if let Ok(mut guard) = ini_cache().lock() {
        *guard = Some(IniCache { sig, val: ini.clone() });
    }
    ini
}

pub fn flush_dns_cache() {
    let _ = Command::new("resolvectl").arg("flush-caches").output();
}

fn probe_dns_real_ip(server_ip: &str) -> bool {
    let Ok(addr) = format!("{server_ip}:53").parse::<SocketAddr>() else { return false };
    let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else { return false };
    let _ = sock.set_read_timeout(Some(Duration::from_millis(400)));
    let _ = sock.set_write_timeout(Some(Duration::from_millis(400)));
    let query: &[u8] = b"\x12\x34\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00\
\x03api\x0csteampowered\x03com\x00\x00\x01\x00\x01";
    if sock.send_to(query, addr).is_err() {
        return false;
    }
    let mut buf = [0u8; 512];
    let Ok((n, _)) = sock.recv_from(&mut buf) else { return false };
    if n < 16 || (buf[3] & 0x0f) != 0 {
        return false;
    }
    let ip = &buf[n - 4..n];
    !(ip[0] == 198 && (ip[1] == 18 || ip[1] == 19)) && ip[0] != 0 && ip[0] != 127
}

fn lladdr_from_neigh_line<'a>(parts: &[&'a str]) -> Option<&'a str> {
    let idx = parts.iter().position(|&x| x == "lladdr")?;
    parts.get(idx + 1).copied()
}

fn find_ipv6_router_ipv4() -> Option<String> {
    let v6_out = Command::new("ip").args(["-6", "neigh", "show"]).output().ok()?;
    let router_macs: BTreeSet<String> = String::from_utf8_lossy(&v6_out.stdout)
        .lines()
        .filter_map(|line| {
            let parts: Vec<&str> = line.split_whitespace().collect();
            parts.contains(&"router").then(|| lladdr_from_neigh_line(&parts))?.map(str::to_ascii_lowercase)
        })
        .collect();
    if router_macs.is_empty() {
        return None;
    }

    let v4_out = Command::new("ip").args(["-4", "neigh", "show"]).output().ok()?;
    String::from_utf8_lossy(&v4_out.stdout).lines().find_map(|line| {
        let parts: Vec<&str> = line.split_whitespace().collect();
        let mac = lladdr_from_neigh_line(&parts)?.to_ascii_lowercase();
        router_macs.contains(&mac).then_some((*parts.first()?).to_string())
    })
}

fn read_default_route_gw() -> String {
    let Ok(out) = Command::new("ip").args(["route", "show", "default"]).output() else {
        return String::new();
    };
    let s = String::from_utf8_lossy(&out.stdout);
    let parts: Vec<&str> = s.split_whitespace().collect();
    parts
        .iter()
        .position(|&x| x == "via")
        .and_then(|i| parts.get(i + 1))
        .map(|ip| (*ip).to_string())
        .unwrap_or_default()
}

pub fn detect_gateway_ip() -> String {
    if let Ok(guard) = gw_cache().lock() {
        if guard.ts.is_some_and(|t| t.elapsed() < Duration::from_secs(60)) && !guard.ip.is_empty() {
            return guard.ip.clone();
        }
    }

    let default_gw = read_default_route_gw();
    let mut chosen = default_gw.clone();

    if let Some(v4_router) = find_ipv6_router_ipv4() {
        if v4_router != default_gw && probe_dns_real_ip(&v4_router) {
            chosen = v4_router;
        }
    }
    if chosen == default_gw && !default_gw.is_empty() && !probe_dns_real_ip(&default_gw) {
        if let Some((prefix, _)) = default_gw.rsplit_once('.') {
            if let Some(cand) = ["1", "254"]
                .into_iter()
                .map(|sfx| format!("{prefix}.{sfx}"))
                .find(|cand| cand != &default_gw && probe_dns_real_ip(cand))
            {
                chosen = cand;
            }
        }
    }

    if let Ok(mut guard) = gw_cache().lock() {
        guard.ts = Some(Instant::now());
        if !chosen.is_empty() {
            guard.ip = chosen.clone();
        }
        return guard.ip.clone();
    }
    chosen
}

pub fn resolve_local_dns_list(custom_dns: &str) -> Vec<String> {
    let custom = custom_dns.trim();
    let mut dns_list: Vec<String> = if !custom.is_empty() {
        custom
            .split(|c: char| c == ',' || c == ';' || c.is_whitespace())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| if s.contains(':') { s.to_string() } else { format!("{s}:53") })
            .collect()
    } else {
        let gw = detect_gateway_ip();
        if !gw.is_empty() && probe_dns_real_ip(&gw) {
            vec![format!("{gw}:53"), "223.5.5.5:53".to_string()]
        } else {
            Vec::new()
        }
    };
    if dns_list.is_empty() {
        dns_list.extend(["223.5.5.5:53".to_string(), "119.29.29.29:53".to_string()]);
    }
    dns_list
}

pub fn ensure_tun_mtu() {
    let target_str = TUN_TARGET_MTU.to_string();
    for iface in list_tun_interfaces() {
        let cur_mtu = fs::read_to_string(format!("/sys/class/net/{iface}/mtu"))
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(0);
        if cur_mtu > TUN_TARGET_MTU {
            let _ = Command::new("ip")
                .args(["link", "set", "dev", &iface, "mtu", &target_str])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

fn run_ipt(args: &[&str]) -> bool {
    Command::new("iptables")
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

pub fn install_mangle_guard() {
    let mut batch = String::from(
        "*mangle\n\
         :LEIGOD_GUARD - [0:0]\n\
         -A LEIGOD_GUARD -o lo -j ACCEPT\n\
         -A LEIGOD_GUARD -m owner --uid-owner 0 -j ACCEPT\n\
         -A LEIGOD_GUARD -d 10.0.0.0/8 -p tcp -j ACCEPT\n\
         -A LEIGOD_GUARD -d 10.0.0.0/8 -p udp ! --dport 53 -j ACCEPT\n\
         -A LEIGOD_GUARD -d 172.16.0.0/12 -p tcp -j ACCEPT\n\
         -A LEIGOD_GUARD -d 172.16.0.0/12 -p udp ! --dport 53 -j ACCEPT\n\
         -A LEIGOD_GUARD -d 192.168.0.0/16 -p tcp -j ACCEPT\n\
         -A LEIGOD_GUARD -d 192.168.0.0/16 -p udp ! --dport 53 -j ACCEPT\n\
         -A LEIGOD_GUARD -d 198.18.0.0/15 -j ACCEPT\n",
    );
    for kw in BYPASS_DNS_KEYWORDS {
        batch.push_str(&format!(
            "-A LEIGOD_GUARD -p udp --dport 53 -m string --algo bm --icase --string {kw} -j ACCEPT\n"
        ));
    }
    if is_scoped_mode() && fs::create_dir_all(GAME_CGROUP_DIR).is_ok() {
        batch.push_str(&format!(
            "-A LEIGOD_GUARD -p udp --dport 53 -j RETURN\n\
             -A LEIGOD_GUARD -m cgroup ! --path {GAME_CGROUP_NAME} -j ACCEPT\n"
        ));
    }
    batch.push_str(
        "-A LEIGOD_GUARD -p tcp -m conntrack --ctstate ESTABLISHED,RELATED -m connmark ! --mark 0x102 -j ACCEPT\n\
         -A LEIGOD_GUARD -p tcp --syn -m conntrack --ctstate NEW -j CONNMARK --set-mark 0x102\n\
         COMMIT\n",
    );

    let restored = Command::new("iptables-restore")
        .arg("--noflush")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .and_then(|mut child| {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(batch.as_bytes());
            }
            child.wait()
        })
        .is_ok_and(|s| s.success());

    if !restored {
        let _ = run_ipt(&["-t", "mangle", "-N", "LEIGOD_GUARD"]);
        let _ = run_ipt(&["-t", "mangle", "-F", "LEIGOD_GUARD"]);
    }

    while run_ipt(&["-t", "mangle", "-D", "OUTPUT", "-j", "LEIGOD_GUARD"]) {}
    let _ = run_ipt(&["-t", "mangle", "-I", "OUTPUT", "1", "-j", "LEIGOD_GUARD"]);
}

pub fn remove_mangle_guard() {
    while run_ipt(&["-t", "mangle", "-D", "OUTPUT", "-j", "LEIGOD_GUARD"]) {}
    let _ = run_ipt(&["-t", "mangle", "-F", "LEIGOD_GUARD"]);
    let _ = run_ipt(&["-t", "mangle", "-X", "LEIGOD_GUARD"]);
}

pub fn run_cleanup_net() {
    let _ = Command::new("/bin/sh")
        .arg(Path::new(LEIGOD_DIR).join("leigod_cleanup_net.sh"))
        .status();
}

pub fn check_firewall_residuals() -> bool {
    let has_tun = has_active_tun();
    let Ok(out) = Command::new("iptables").args(["-t", "mangle", "-S", "OUTPUT"]).output() else {
        return false;
    };
    let s = String::from_utf8_lossy(&out.stdout);
    let has_rules = s.contains("0x10") || s.contains("GAMEACC");

    if is_stop_enforced() {
        if has_rules || has_tun {
            run_cleanup_net();
            flush_dns_cache();
            FW_VERIFIED_CLEAN.store(false, Ordering::SeqCst);
        } else {
            FW_VERIFIED_CLEAN.store(true, Ordering::SeqCst);
        }
        return false;
    }
    if has_rules {
        FW_VERIFIED_CLEAN.store(false, Ordering::SeqCst);
        if has_tun {
            ensure_tun_mtu();
        }
        if !s.lines().nth(1).is_some_and(|l| l.contains("LEIGOD_GUARD")) {
            install_mangle_guard();
        }
        return true;
    }
    if s.contains("-A OUTPUT -j LEIGOD_GUARD") {
        remove_mangle_guard();
    }
    FW_VERIFIED_CLEAN.store(!has_tun, Ordering::SeqCst);
    false
}

pub fn check_firewall_periodic(force: bool) {
    let tun_up = has_active_tun();
    if !force && !tun_up && FW_VERIFIED_CLEAN.load(Ordering::SeqCst) {
        return;
    }
    if !force && tun_up && !is_stop_enforced() {
        let recent = last_fw_check()
            .lock()
            .ok()
            .is_some_and(|ts| ts.is_some_and(|t| t.elapsed() < Duration::from_secs(10)));
        if recent {
            return;
        }
    }
    let _ = check_firewall_residuals();
    if let Ok(mut ts) = last_fw_check().lock() {
        *ts = Some(Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_meta(exe_path: &str, comm: &str, argv: &[&str], cgroup: &str) -> ProcMeta {
        ProcMeta {
            pid: 4242,
            ppid: 1000,
            uid: 1000,
            comm: comm.to_string(),
            exe_path: exe_path.to_string(),
            exe_name: path_basename(exe_path).unwrap_or("").to_string(),
            argv: argv.iter().map(|s| (*s).to_string()).collect(),
            cgroup_path: cgroup.to_string(),
        }
    }

    #[test]
    fn test_parse_cgroup_v2_path() {
        assert_eq!(
            parse_cgroup_v2_path("0::/user.slice/user-1000.slice/session-3.scope\n").as_deref(),
            Some("user.slice/user-1000.slice/session-3.scope")
        );
        assert_eq!(parse_cgroup_v2_path("0::/leinux-games\n"), None);
        assert_eq!(parse_cgroup_v2_path("0::/\n"), None);
    }

    #[test]
    fn test_proc_matches_target_variants() {
        let cordial = sample_meta(
            "/usr/bin/cordial-shell",
            "cordial-shell",
            &["/usr/bin/cordial-shell"],
            "0::/user.slice/user-1000.slice/app.slice",
        );
        assert!(proc_matches_target(&cordial, "cordial-shell"));
        assert!(proc_matches_target(&cordial, "CORDIAL-SHELL"));
        assert!(proc_matches_target(&cordial, "/usr/bin/cordial-shell"));
        assert!(!proc_matches_target(&cordial, "cordial-run"));

        let wine_game = sample_meta(
            "/usr/bin/wine64-preloader",
            "eldenring.exe",
            &["/usr/bin/wine64-preloader", "C:\\Games\\EldenRing\\eldenring.exe"],
            "0::/user.slice/user-1000.slice",
        );
        assert!(proc_matches_target(&wine_game, "eldenring.exe"));
        assert_eq!(canonical_display_exec(&wine_game).as_deref(), Some("eldenring.exe"));

        let flatpak_app = sample_meta(
            "/app/bin/sober",
            "sober",
            &["sober"],
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-flatpak-org.vinegarhq.Sober-1234.scope",
        );
        assert!(proc_matches_target(&flatpak_app, "org.vinegarhq.Sober"));
        assert!(proc_matches_target(&flatpak_app, "sober"));

        let leinux_proc = sample_meta("/usr/bin/leinux", "leinux", &["leinux"], "0::/user.slice");
        assert!(!proc_matches_target(&leinux_proc, "leinux"));
    }

    #[test]
    fn test_normalize_target_apps() {
        let input = vec![
            " cordial-shell ".to_string(),
            "".to_string(),
            "CORDIAL-SHELL".to_string(),
            "steam".to_string(),
        ];
        assert_eq!(
            normalize_target_apps(&input),
            vec!["cordial-shell".to_string(), "steam".to_string()]
        );
    }
}
