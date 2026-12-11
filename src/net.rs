use crate::types::{IniValues, LEIGOD_DIR};
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::collections::{BTreeSet, HashMap};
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

static STOP_ENFORCED: AtomicBool = AtomicBool::new(false);
static SCOPED_MODE: AtomicBool = AtomicBool::new(false);
static FW_VERIFIED_CLEAN: AtomicBool = AtomicBool::new(false);
static CACHED_PLUGIN_PID: AtomicU32 = AtomicU32::new(0);

macro_rules! lazy_mutex {
    ($fn_name:ident, $ty:ty, $init:expr) => {
        fn $fn_name() -> &'static Mutex<$ty> {
            static CELL: OnceLock<Mutex<$ty>> = OnceLock::new();
            CELL.get_or_init(|| Mutex::new($init))
        }
    };
}
lazy_mutex!(gw_cache, (Option<Instant>, String), (None, String::new()));
lazy_mutex!(scoped_roots, BTreeSet<u32>, BTreeSet::new());
lazy_mutex!(original_cgroups, HashMap<u32, String>, HashMap::new());
lazy_mutex!(last_fw_check, Option<Instant>, None);

pub fn file_sig(path: &Path) -> (u64, u64) {
    fs::metadata(path).map(|m| (m.mtime_nsec() as u64, m.len())).unwrap_or((0, 0))
}

fn pid_alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

pub fn set_stop_enforced(enforced: bool) {
    STOP_ENFORCED.store(enforced, Ordering::SeqCst);
    FW_VERIFIED_CLEAN.store(false, Ordering::SeqCst);
}

pub fn is_stop_enforced() -> bool {
    STOP_ENFORCED.load(Ordering::SeqCst)
}

pub fn is_scoped_mode() -> bool {
    SCOPED_MODE.load(Ordering::SeqCst)
}

pub fn set_scoped_mode(scoped: bool) {
    SCOPED_MODE.store(scoped, Ordering::SeqCst);
    FW_VERIFIED_CLEAN.store(false, Ordering::SeqCst);
    if !scoped {
        if let Ok(mut roots) = scoped_roots().lock() {
            roots.clear();
        }
        for pid in read_game_cgroup_pids() {
            restore_pid_cgroup(pid);
        }
        if let Ok(mut map) = original_cgroups().lock() {
            map.retain(|&p, _| pid_alive(p));
        }
    }
}

pub fn unregister_scoped_root_pid(pid: u32) {
    if let Ok(mut roots) = scoped_roots().lock() {
        roots.remove(&pid);
        roots.retain(|&p| pid_alive(p));
    }
}

fn parse_cgroup_v2_path(content: &str) -> Option<String> {
    content.lines().find_map(|line| {
        let trimmed = line.strip_prefix("0::")?.trim().trim_start_matches('/');
        (!trimmed.is_empty() && trimmed != GAME_CGROUP_NAME).then(|| trimmed.to_string())
    })
}

fn read_game_cgroup_pids() -> BTreeSet<u32> {
    fs::read_to_string(Path::new(GAME_CGROUP_DIR).join("cgroup.procs"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.trim().parse().ok())
        .collect()
}

fn move_pid_to_game_cgroup(pid: u32) -> Result<(), String> {
    if !pid_alive(pid) {
        return Err(format!("目标进程 {pid} 不存在"));
    }
    fs::create_dir_all(GAME_CGROUP_DIR).map_err(|e| format!("无法创建游戏 cgroup ({GAME_CGROUP_DIR}): {e}"))?;
    if let Some(orig) = fs::read_to_string(format!("/proc/{pid}/cgroup")).ok().and_then(|s| parse_cgroup_v2_path(&s)) {
        if let Ok(mut map) = original_cgroups().lock() {
            map.entry(pid).or_insert(orig);
        }
    }
    fs::write(Path::new(GAME_CGROUP_DIR).join("cgroup.procs"), format!("{pid}\n"))
        .map_err(|e| format!("无法将进程 {pid} 移入游戏 cgroup: {e}"))
}

fn restore_pid_cgroup(pid: u32) {
    let orig = original_cgroups().lock().ok().and_then(|mut m| m.remove(&pid));
    if !pid_alive(pid) {
        return;
    }
    let mut targets: Vec<PathBuf> = orig.into_iter().map(|rel| Path::new("/sys/fs/cgroup").join(rel).join("cgroup.procs")).collect();
    if let Ok(meta) = fs::metadata(format!("/proc/{pid}")) {
        targets.push(PathBuf::from(format!("/sys/fs/cgroup/user.slice/user-{}.slice/cgroup.procs", meta.uid())));
        targets.push(PathBuf::from("/sys/fs/cgroup/user.slice/cgroup.procs"));
    }
    let _ = targets.into_iter().find(|p| p.exists() && fs::write(p, format!("{pid}\n")).is_ok());
}

pub fn attach_pid_to_game_cgroup(pid: u32) -> Result<(), String> {
    move_pid_to_game_cgroup(pid)?;
    if let Ok(mut roots) = scoped_roots().lock() {
        roots.retain(|&p| pid_alive(p));
        roots.insert(pid);
    }
    set_scoped_mode(true);
    Ok(())
}

fn sync_descendants_to_game_cgroup() {
    let in_cg = read_game_cgroup_pids();
    let mut seeds = in_cg.clone();
    if let Ok(mut roots) = scoped_roots().lock() {
        roots.retain(|&p| pid_alive(p));
        seeds.extend(roots.iter().copied());
    }
    if seeds.is_empty() {
        return;
    }
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for entry in fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else { continue };
        if let Some(ppid) = stat.rsplit_once(')').and_then(|(_, a)| a.split_whitespace().nth(1)?.parse::<u32>().ok()) {
            if ppid > 1 {
                children.entry(ppid).or_default().push(pid);
            }
        }
    }
    let (mut visited, mut stack) = (seeds.clone(), seeds.into_iter().collect::<Vec<_>>());
    while let Some(cur) = stack.pop() {
        for &k in children.get(&cur).into_iter().flatten() {
            if visited.insert(k) {
                stack.push(k);
            }
        }
    }
    for pid in visited.into_iter().filter(|p| !in_cg.contains(p)) {
        let _ = move_pid_to_game_cgroup(pid);
    }
}

pub fn count_game_cgroup_procs(exclude_pid: Option<u32>) -> usize {
    if is_scoped_mode() {
        sync_descendants_to_game_cgroup();
    }
    read_game_cgroup_pids().into_iter().filter(|&p| Some(p) != exclude_pid && pid_alive(p)).count()
}

pub fn state_dir() -> PathBuf {
    PathBuf::from(env::var("LEIGOD_STATE_DIR").unwrap_or_else(|_| "/var/lib/leigod".into()))
}

pub fn read_json_or_default<T: DeserializeOwned + Default>(path: &Path) -> T {
    fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

pub fn write_json_atomic<T: Serialize>(path: &Path, val: &T, pretty: bool, mode: Option<u32>) {
    if let Some(p) = path.parent() {
        let _ = fs::create_dir_all(p);
    }
    let Ok(body) = (if pretty { serde_json::to_string_pretty(val) } else { serde_json::to_string(val) }) else { return };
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
        .find_map(|p| fs::read_to_string(p).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()))
        .unwrap_or_default()
}

pub fn list_tun_interfaces() -> Vec<String> {
    let mut tuns: Vec<String> = fs::read_dir("/sys/class/net")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with("tun_"))
        .collect();
    tuns.sort_by(|a, b| (a != "tun_PC").cmp(&(b != "tun_PC")).then_with(|| a.cmp(b)));
    tuns
}

pub fn has_active_tun() -> bool {
    Path::new("/sys/class/net/tun_PC").exists() || !list_tun_interfaces().is_empty()
}

pub fn read_iface_bytes(iface: &str) -> (u64, u64) {
    let stat = |name: &str| fs::read_to_string(format!("/sys/class/net/{iface}/statistics/{name}")).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
    (stat("rx_bytes"), stat("tx_bytes"))
}

pub fn probe_udp_6066() -> &'static str {
    let up = ["/proc/net/udp", "/proc/net/udp6"].into_iter().any(|p| {
        fs::read_to_string(p).is_ok_and(|t| {
            t.lines().skip(1).any(|l| l.split_whitespace().nth(1).and_then(|a| a.split(':').nth(1)).is_some_and(|x| x.eq_ignore_ascii_case("17b2")))
        })
    });
    if up { "监听正常 (6066/udp)" } else { "未检测到 6066/udp 监听" }
}

fn is_plugin_pid(pid: u32) -> bool {
    pid > 0 && fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|c| c.windows(19).any(|w| w == b"acc-gw.router.amd64"))
}

pub fn find_plugin_pid() -> Option<u32> {
    let cached = CACHED_PLUGIN_PID.load(Ordering::Relaxed);
    if is_plugin_pid(cached) {
        return Some(cached);
    }
    let found = fs::read_dir("/proc").ok()?.flatten().find_map(|e| {
        let pid = e.file_name().into_string().ok()?.parse::<u32>().ok()?;
        is_plugin_pid(pid).then_some(pid)
    })?;
    CACHED_PLUGIN_PID.store(found, Ordering::Relaxed);
    Some(found)
}

pub fn check_plugin_service() -> (bool, String) {
    if find_plugin_pid().is_some() {
        return (true, "active".into());
    }
    match Command::new("systemctl").args(["is-active", crate::CORE_SERVICE]).output() {
        Ok(o) => {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            (o.status.success() || s == "activating", if s.is_empty() { "inactive".into() } else { s })
        }
        Err(_) => (false, "unknown".into()),
    }
}

pub fn read_ini_values() -> IniValues {
    let base = Path::new(LEIGOD_DIR).join("config");
    let mut ini = IniValues::default();
    for file in ["acc_version.ini", "accelerator.ini"] {
        if let Ok(text) = fs::read_to_string(base.join(file)) {
            for (k, v) in text.lines().filter_map(|l| l.trim().split_once('=')) {
                let val = v.trim();
                if val.is_empty() {
                    continue;
                }
                match k.trim().to_ascii_lowercase().as_str() {
                    "version" if file == "acc_version.ini" => ini.version = val.into(),
                    "token" | "bind_token" | "rtoken" => ini.rtoken = val.into(),
                    "user_id" | "userid" => ini.user_id = val.into(),
                    _ => {}
                }
            }
        }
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
    let q = b"\x12\x34\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00\x03api\x0csteampowered\x03com\x00\x00\x01\x00\x01";
    let mut buf = [0u8; 512];
    if sock.send_to(q, addr).is_err() {
        return false;
    }
    let Ok((n, _)) = sock.recv_from(&mut buf) else { return false };
    if n < 16 || (buf[3] & 0x0f) != 0 {
        return false;
    }
    let ip = &buf[n - 4..n];
    !(ip[0] == 198 && (ip[1] == 18 || ip[1] == 19)) && ip[0] != 0 && ip[0] != 127
}

fn lladdr<'a>(parts: &[&'a str]) -> Option<&'a str> {
    parts.get(parts.iter().position(|&x| x == "lladdr")? + 1).copied()
}

pub fn detect_gateway_ip() -> String {
    if let Ok(g) = gw_cache().lock() {
        if g.0.is_some_and(|t| t.elapsed() < Duration::from_secs(60)) && !g.1.is_empty() {
            return g.1.clone();
        }
    }
    let default_gw = Command::new("ip").args(["route", "show", "default"]).output().ok().and_then(|o| {
        let s = String::from_utf8_lossy(&o.stdout);
        let p: Vec<&str> = s.split_whitespace().collect();
        p.get(p.iter().position(|&x| x == "via")? + 1).map(|ip| (*ip).to_string())
    }).unwrap_or_default();

    let v6_router_v4 = (|| -> Option<String> {
        let v6 = Command::new("ip").args(["-6", "neigh", "show"]).output().ok()?;
        let macs: BTreeSet<String> = String::from_utf8_lossy(&v6.stdout).lines().filter_map(|l| {
            let p: Vec<&str> = l.split_whitespace().collect();
            p.contains(&"router").then(|| lladdr(&p))?.map(str::to_ascii_lowercase)
        }).collect();
        if macs.is_empty() {
            return None;
        }
        let v4 = Command::new("ip").args(["-4", "neigh", "show"]).output().ok()?;
        String::from_utf8_lossy(&v4.stdout).lines().find_map(|l| {
            let p: Vec<&str> = l.split_whitespace().collect();
            let ip = *p.first()?;
            macs.contains(&lladdr(&p)?.to_ascii_lowercase()).then(|| ip.to_string())
        })
    })();

    let mut chosen = default_gw.clone();
    if let Some(v4) = v6_router_v4.filter(|ip| ip != &default_gw && probe_dns_real_ip(ip)) {
        chosen = v4;
    } else if !default_gw.is_empty() && !probe_dns_real_ip(&default_gw) {
        if let Some((prefix, _)) = default_gw.rsplit_once('.') {
            if let Some(c) = ["1", "254"].into_iter().map(|s| format!("{prefix}.{s}")).find(|c| c != &default_gw && probe_dns_real_ip(c)) {
                chosen = c;
            }
        }
    }
    if let Ok(mut g) = gw_cache().lock() {
        g.0 = Some(Instant::now());
        if !chosen.is_empty() {
            g.1 = chosen.clone();
        }
        return g.1.clone();
    }
    chosen
}

pub fn resolve_local_dns_list(custom_dns: &str) -> Vec<String> {
    let mut dns: Vec<String> = if !custom_dns.trim().is_empty() {
        custom_dns
            .split(|c: char| c == ',' || c == ';' || c.is_whitespace())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| if s.contains(':') { s.into() } else { format!("{s}:53") })
            .collect()
    } else {
        let gw = detect_gateway_ip();
        if !gw.is_empty() && probe_dns_real_ip(&gw) { vec![format!("{gw}:53"), "223.5.5.5:53".into()] } else { Vec::new() }
    };
    if dns.is_empty() {
        dns.extend(["223.5.5.5:53".into(), "119.29.29.29:53".into()]);
    }
    dns
}

pub fn ensure_tun_mtu() {
    let target = TUN_TARGET_MTU.to_string();
    for iface in list_tun_interfaces() {
        let cur = fs::read_to_string(format!("/sys/class/net/{iface}/mtu")).ok().and_then(|s| s.trim().parse::<u32>().ok()).unwrap_or(0);
        if cur > TUN_TARGET_MTU {
            let _ = Command::new("ip").args(["link", "set", "dev", &iface, "mtu", &target]).stdout(Stdio::null()).stderr(Stdio::null()).status();
        }
    }
}

fn run_ipt(args: &[&str]) -> bool {
    Command::new("iptables").args(args).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

pub fn install_mangle_guard() {
    let mut batch = String::from(
        "*mangle\n:LEIGOD_GUARD - [0:0]\n\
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
        batch.push_str(&format!("-A LEIGOD_GUARD -p udp --dport 53 -m string --algo bm --icase --string {kw} -j ACCEPT\n"));
    }
    if is_scoped_mode() && fs::create_dir_all(GAME_CGROUP_DIR).is_ok() {
        batch.push_str(&format!("-A LEIGOD_GUARD -p udp --dport 53 -j RETURN\n-A LEIGOD_GUARD -m cgroup ! --path {GAME_CGROUP_NAME} -j ACCEPT\n"));
    }
    batch.push_str(
        "-A LEIGOD_GUARD -p tcp -m conntrack --ctstate ESTABLISHED,RELATED -m connmark ! --mark 0x102 -j ACCEPT\n\
         -A LEIGOD_GUARD -p tcp --syn -m conntrack --ctstate NEW -j CONNMARK --set-mark 0x102\nCOMMIT\n",
    );

    let ok = Command::new("iptables-restore")
        .arg("--noflush")
        .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null())
        .spawn()
        .and_then(|mut c| {
            if let Some(mut s) = c.stdin.take() {
                let _ = s.write_all(batch.as_bytes());
            }
            c.wait()
        })
        .is_ok_and(|s| s.success());
    if !ok {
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
    let _ = Command::new("/bin/sh").arg(Path::new(LEIGOD_DIR).join("leigod_cleanup_net.sh")).status();
}

pub fn check_firewall_periodic(force: bool) {
    let has_tun = has_active_tun();
    if !force && !has_tun && FW_VERIFIED_CLEAN.load(Ordering::SeqCst) {
        return;
    }
    if !force && has_tun && !is_stop_enforced()
        && last_fw_check().lock().ok().is_some_and(|ts| ts.is_some_and(|t| t.elapsed() < Duration::from_secs(10)))
    {
        return;
    }
    if let Ok(out) = Command::new("iptables").args(["-t", "mangle", "-S", "OUTPUT"]).output() {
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
        } else if has_rules {
            FW_VERIFIED_CLEAN.store(false, Ordering::SeqCst);
            if has_tun {
                ensure_tun_mtu();
            }
            if !s.lines().nth(1).is_some_and(|l| l.contains("LEIGOD_GUARD")) {
                install_mangle_guard();
            }
        } else {
            if s.contains("-A OUTPUT -j LEIGOD_GUARD") {
                remove_mangle_guard();
            }
            FW_VERIFIED_CLEAN.store(!has_tun, Ordering::SeqCst);
        }
    }
    if let Ok(mut ts) = last_fw_check().lock() {
        *ts = Some(Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_cgroup_v2_path() {
        assert_eq!(parse_cgroup_v2_path("0::/user.slice/user-1000.slice/session-3.scope\n").as_deref(), Some("user.slice/user-1000.slice/session-3.scope"));
        assert_eq!(parse_cgroup_v2_path("0::/leinux-games\n"), None);
        assert_eq!(parse_cgroup_v2_path("0::/\n"), None);
    }
}
