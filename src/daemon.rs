use crate::net::{
    attach_pid_to_game_cgroup, check_firewall_periodic, check_plugin_service,
    count_game_cgroup_procs, ensure_tun_mtu, flush_dns_cache, has_active_tun, install_mangle_guard,
    is_scoped_mode, list_tun_interfaces, probe_udp_6066, read_iface_bytes, read_ini_values,
    resolve_local_dns_list, run_cleanup_net, set_scoped_mode, set_stop_enforced,
    unregister_scoped_root_pid,
};
use crate::profiles::{
    clear_active_node_state, current_active_node_endpoint, invalidate_profile_cache,
    mark_current_node_excluded, prepare_live_conf, refresh_cloud_profiles, sanitize_acc_conf,
    scan_profiles,
};
use crate::rpc::{
    core_rpc, ensure_router_bound, fetch_account_snapshot, is_valid_ptoken, load_account_config,
    pause_account_time, query_active_acc_state, refresh_web_token, resolve_p_token,
    save_account_config, webapi_post_with_auto_renew,
};
use crate::types::{DaemonSnapshot, ProfileSummary};
use crate::{load_host_port, CORE_SERVICE};
use serde::Serialize;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

const MAX_BODY_BYTES: usize = 512 * 1024;
static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

fn send_json<T: Serialize>(mut stream: TcpStream, status: u16, val: &T) {
    let reason = match status {
        400 => "Bad Request",
        404 => "Not Found",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        _ => "OK",
    };
    let body = serde_json::to_vec(val).unwrap_or_else(|_| b"{}".to_vec());
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(&body);
}

fn query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query.split('&').find_map(|p| p.split_once('=').filter(|(k, _)| *k == key).map(|(_, v)| v))
}

fn build_daemon_snapshot(known_rev: u64, include_account: bool) -> DaemonSnapshot {
    let (service_active, service_state) = check_plugin_service();
    let tuns = list_tun_interfaces();
    let (tun_interface, traffic_iface, rx_bytes, tx_bytes) = tuns.first().map_or_else(
        || ("未创建 (开启加速后生成)".into(), String::new(), 0, 0),
        |first| {
            let (rx, tx) = read_iface_bytes(first);
            (tuns.join(", "), first.clone(), rx, tx)
        },
    );
    let ini = read_ini_values();
    let (stored, rev) = scan_profiles();
    let acc = query_active_acc_state(&ini.rtoken);
    let acct_cfg = load_account_config();
    DaemonSnapshot {
        service_active,
        service_state,
        tun_interface,
        traffic_iface,
        rx_bytes,
        tx_bytes,
        udp_6066: probe_udp_6066().into(),
        version: ini.version,
        is_accelerating: acc.is_accelerating,
        scoped_procs: if is_scoped_mode() { count_game_cgroup_procs(None) } else { 0 },
        active_area: acc.active_area,
        active_node: if acc.is_accelerating { current_active_node_endpoint() } else { String::new() },
        last_area: acct_cfg.last_area,
        net_delay: acc.net_delay,
        loss_rate: acc.loss_rate,
        profiles_rev: rev,
        profiles: (known_rev != rev || known_rev == 0)
            .then(|| stored.into_iter().map(|p| p.summary).collect::<Vec<ProfileSummary>>()),
        account: include_account.then(fetch_account_snapshot),
    }
}

fn execute_start_for_conf(catalog: i64, sub_catalog: i64, raw_conf: &Value) -> Result<Value, String> {
    set_stop_enforced(false);
    let cfg = load_account_config();
    let p_tok = resolve_p_token(&cfg);
    if !p_tok.is_empty() {
        let _ = ensure_router_bound(&p_tok, &cfg.user_id, &cfg.app_id, &cfg.req_channel, false);
    }
    let ini = read_ini_values();
    let uid = if !cfg.user_id.trim().is_empty() { &cfg.user_id } else { &ini.user_id };
    let (sanitized, _) = sanitize_acc_conf(raw_conf, &resolve_local_dns_list(&cfg.custom_dns));
    let area = sanitized["game"]["area"].as_str().unwrap_or("").trim().to_lowercase();
    if !area.is_empty() && cfg.last_area != area {
        let mut updated = cfg.clone();
        updated.last_area = area;
        save_account_config(&updated);
    }
    let live_conf = prepare_live_conf(sanitized, &p_tok, uid, &cfg.app_id, &cfg.req_channel);
    install_mangle_guard();
    let resp = core_rpc("STARTACC", json!({"token": ini.rtoken, "catalog": catalog, "subCatalog": sub_catalog, "conf": live_conf}), 5000)?;
    if resp["code"].as_i64() == Some(0) {
        for _ in 0..45 {
            if has_active_tun() {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        ensure_tun_mtu();
    }
    install_mangle_guard();
    flush_dns_cache();
    Ok(resp)
}

fn acc_ok(area: &str, name: &str) -> (u16, Value) {
    (200, json!({"ok": true, "code": 0, "area": area, "name": name, "node": current_active_node_endpoint()}))
}

fn handle_acc_start(req: &Value) -> (u16, Value) {
    let mut area = req["area"].as_str().unwrap_or("").trim().to_lowercase();
    if area.is_empty() {
        area = load_account_config().last_area.trim().to_lowercase();
    }
    if area.is_empty() {
        return (400, json!({"ok": false, "msg": "未选择加速区服，首次使用请先选择区服（可用 lgd --list 查看）"}));
    }
    let (profiles, _) = scan_profiles();
    let Some(prof) = profiles.iter().find(|p| p.summary.area.eq_ignore_ascii_case(&area)) else {
        let avail: Vec<&str> = profiles.iter().map(|p| p.summary.area.as_str()).collect();
        return (400, json!({"ok": false, "msg": format!("未知区服 '{area}'，可用: {}", avail.join(", "))}));
    };

    let cgroup_pid = req["cgroup_pid"].as_u64().and_then(|n| u32::try_from(n).ok());
    if let Some(pid) = cgroup_pid {
        if let Err(msg) = attach_pid_to_game_cgroup(pid) {
            return (500, json!({"ok": false, "msg": msg}));
        }
        thread::spawn(|| {
            for _ in 0..24 {
                thread::sleep(Duration::from_millis(250));
                if !is_scoped_mode() {
                    break;
                }
                let _ = count_game_cgroup_procs(None);
            }
        });
    } else if count_game_cgroup_procs(None) == 0 {
        set_scoped_mode(false);
    }

    if req["recover"].as_bool().unwrap_or(true) {
        let _ = webapi_post_with_auto_renew("/api/user/recover");
    }
    if has_active_tun() {
        let cur = query_active_acc_state(&read_ini_values().rtoken);
        if !cur.active_area.is_empty() && !cur.active_area.eq_ignore_ascii_case(&prof.summary.area) {
            clear_active_node_state();
        }
        if cgroup_pid.is_some() && cur.is_accelerating && cur.active_area.eq_ignore_ascii_case(&prof.summary.area) {
            ensure_tun_mtu();
            install_mangle_guard();
            return acc_ok(&prof.summary.area, &prof.summary.name);
        }
    }

    let res = execute_start_for_conf(prof.summary.catalog, prof.summary.sub_catalog, &prof.conf);
    match res {
        Ok(r) if r["code"].as_i64() == Some(0) => acc_ok(&prof.summary.area, &prof.summary.name),
        other => {
            if cgroup_pid.is_some() && count_game_cgroup_procs(cgroup_pid) == 0 {
                set_scoped_mode(false);
            }
            match other {
                Ok(r) => (502, json!({"ok": false, "code": r["code"], "msg": "启动加速失败", "rpc": r})),
                Err(e) => (502, json!({"ok": false, "code": -1, "msg": e})),
            }
        }
    }
}

fn handle_switch_node() -> (u16, Value) {
    let cur = query_active_acc_state(&read_ini_values().rtoken);
    if !cur.is_accelerating || cur.active_area.is_empty() {
        return (400, json!({"ok": false, "msg": "当前未处于加速状态，请先启动加速"}));
    }
    let (profiles, _) = scan_profiles();
    let Some(prof) = profiles.iter().find(|p| p.summary.area.eq_ignore_ascii_case(&cur.active_area)) else {
        return (400, json!({"ok": false, "msg": format!("未找到区服 '{}' 的节点配置", cur.active_area)}));
    };
    mark_current_node_excluded(&prof.summary.area);
    match execute_start_for_conf(prof.summary.catalog, prof.summary.sub_catalog, &prof.conf) {
        Ok(r) if r["code"].as_i64() == Some(0) => acc_ok(&prof.summary.area, &prof.summary.name),
        Ok(r) => (502, json!({"ok": false, "code": r["code"], "msg": "切换节点失败", "rpc": r})),
        Err(e) => (502, json!({"ok": false, "code": -1, "msg": e})),
    }
}

fn handle_save_token(req: &Value) -> Value {
    let mut cfg = load_account_config();
    let mut need_check = false;
    if let Some(raw) = req["account_token"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        let tok = if raw.starts_with('{') {
            serde_json::from_str::<Value>(raw)
                .ok()
                .and_then(|v| ["account_token", "p_token", "token"].into_iter().find_map(|k| v[k].as_str().map(str::to_string)))
                .unwrap_or_else(|| raw.to_string())
        } else {
            raw.to_string()
        };
        need_check = true;
        if is_valid_ptoken(&tok) {
            cfg.p_token = tok.clone();
            cfg.app_id.clear();
            cfg.req_channel.clear();
            if refresh_web_token(&mut cfg, &tok).is_some() {
                if !cfg.user_id.is_empty() {
                    let _ = ensure_router_bound(&tok, &cfg.user_id, &cfg.app_id, &cfg.req_channel, false);
                }
            } else {
                cfg.account_token.clear();
            }
        } else {
            cfg.account_token = tok;
            let p_tok = resolve_p_token(&cfg);
            if !p_tok.is_empty() {
                cfg.p_token = p_tok;
            }
        }
    }
    if let Some(ap) = req["auto_pause_on_stop"].as_bool() {
        cfg.auto_pause_on_stop = ap;
    }
    if let Some(la) = req.get("last_area").and_then(Value::as_str) {
        cfg.last_area = la.trim().to_lowercase();
    }
    let dns_changed = req.get("custom_dns").and_then(Value::as_str).map(|s| cfg.custom_dns = s.trim().into()).is_some();

    save_account_config(&cfg);
    if need_check || dns_changed {
        invalidate_profile_cache();
    }
    if dns_changed {
        let _ = scan_profiles();
    }
    let info = if need_check { webapi_post_with_auto_renew("/api/user/info").unwrap_or_else(|_| json!({})) } else { json!({}) };
    json!({"ok": true, "auto_pause_on_stop": cfg.auto_pause_on_stop, "custom_dns": cfg.custom_dns, "last_area": cfg.last_area, "response": info})
}

fn read_http_request(stream: &TcpStream) -> Result<(String, String, String, Value), u16> {
    let mut reader = BufReader::new(stream.try_clone().map_err(|_| 400u16)?);
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() || line.is_empty() {
        return Err(400);
    }
    let mut parts = line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else { return Err(400) };
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let (method, path, query) = (method.into(), path.into(), query.into());
    let mut len = 0usize;
    loop {
        line.clear();
        if reader.read_line(&mut line).is_err() || matches!(line.as_str(), "" | "\n" | "\r\n") {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                len = v.trim().parse().unwrap_or(0);
            }
        }
    }
    if len > MAX_BODY_BYTES {
        return Err(413);
    }
    let mut buf = vec![0u8; len];
    if len > 0 && reader.read_exact(&mut buf).is_err() {
        return Err(400);
    }
    let body = if buf.is_empty() { json!({}) } else { serde_json::from_slice(&buf).unwrap_or_else(|_| json!({})) };
    Ok((method, path, query, body))
}

fn handle_client(stream: TcpStream) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let (method, path, query, req) = match read_http_request(&stream) {
        Ok(r) => r,
        Err(413) => return send_json(stream, 413, &json!({"error": "Payload too large"})),
        Err(_) => return,
    };

    let (code, val) = match (method.as_str(), path.as_str()) {
        ("GET", "/api/status") => {
            let rev = query_param(&query, "known_rev").and_then(|s| s.parse().ok()).unwrap_or(0);
            return send_json(stream, 200, &build_daemon_snapshot(rev, query_param(&query, "include_account") == Some("1")));
        }
        ("POST", "/api/acc/start") => handle_acc_start(&req),
        ("POST", "/api/acc/switch-node") => handle_switch_node(),
        ("POST", "/api/acc/release-cgroup") => {
            let ex = req["pid"].as_u64().and_then(|n| u32::try_from(n).ok());
            if let Some(pid) = ex {
                unregister_scoped_root_pid(pid);
            }
            let rem = count_game_cgroup_procs(ex);
            if is_scoped_mode() && rem == 0 {
                (200, json!({"ok": true, "paused": true, "remaining": 0, "pause": pause_account_time()}))
            } else {
                (200, json!({"ok": true, "paused": false, "remaining": rem}))
            }
        }
        ("POST", "/api/device/repair") => {
            let cfg = load_account_config();
            let p_tok = resolve_p_token(&cfg);
            if !p_tok.is_empty() {
                let _ = ensure_router_bound(&p_tok, &cfg.user_id, &cfg.app_id, &cfg.req_channel, true);
            }
            let ini = read_ini_values();
            match core_rpc("AUTOREPAIRBOUND", json!({"rToken": ini.rtoken, "userId": ini.user_id}), 5000) {
                Ok(r) => (200, r),
                Err(e) => (502, json!({"code": -1, "err": format!("连接 127.0.0.1:5588/ws 失败: {e}")})),
            }
        }
        ("POST", "/api/cleanup-net") => {
            run_cleanup_net();
            (200, json!({"ok": true, "msg": "已清理 GAMEACC 链、策略路由表 99、ipset 与残留 tun 接口"}))
        }
        ("POST", "/api/profiles/refresh") => match refresh_cloud_profiles(8) {
            Ok(n) => (200, json!({"ok": true, "count": n, "msg": format!("已从雷神云端同步 {n} 个区服最新节点池")})),
            Err(msg) => (502, json!({"ok": false, "msg": msg})),
        },
        ("POST", "/api/service-restart") => {
            let ok = Command::new("systemctl").args(["restart", CORE_SERVICE]).status().is_ok_and(|s| s.success());
            let msg = if ok { format!("已安全重启 {CORE_SERVICE} 守护服务") } else { "重启服务失败".into() };
            (if ok { 200 } else { 500 }, json!({"ok": ok, "msg": msg}))
        }
        ("POST", "/api/account/save-token") => (200, handle_save_token(&req)),
        ("POST", "/api/account/pause") => (200, pause_account_time()),
        ("POST", "/api/account/recover") => match webapi_post_with_auto_renew("/api/user/recover") {
            Ok(r) => (200, r),
            Err(e) => (502, json!({"code": -1, "msg": e})),
        },
        _ => (404, json!({"error": "Not found"})),
    };
    send_json(stream, code, &val);
}

extern "C" fn on_sigterm(_sig: libc::c_int) {
    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
}

pub fn run_daemon() {
    unsafe {
        let h = on_sigterm as *const () as libc::sighandler_t;
        libc::signal(libc::SIGTERM, h);
        libc::signal(libc::SIGINT, h);
    }
    let (host, port) = load_host_port();
    let bind_addr = format!("{host}:{port}");
    let listener = TcpListener::bind(&bind_addr).expect("Failed to bind daemon HTTP port");

    let (tx, rx) = mpsc::sync_channel::<TcpStream>(32);
    let shared_rx = Arc::new(Mutex::new(rx));
    for _ in 0..6 {
        let wrx = Arc::clone(&shared_rx);
        thread::spawn(move || {
            while let Some(s) = wrx.lock().ok().and_then(|g| g.recv().ok()) {
                handle_client(s);
            }
        });
    }
    if has_active_tun() {
        ensure_tun_mtu();
    }

    let wake = bind_addr.clone();
    thread::spawn(move || {
        let (mut tick, mut empty) = (0u32, 0u8);
        loop {
            if SHUTDOWN_REQUESTED.load(Ordering::SeqCst) {
                let _ = TcpStream::connect(&wake);
                break;
            }
            if tick.is_multiple_of(10) {
                if has_active_tun() || tick.is_multiple_of(50) {
                    let _ = scan_profiles();
                }
                if is_scoped_mode() && count_game_cgroup_procs(None) == 0 {
                    empty = empty.saturating_add(1);
                    if empty >= 2 {
                        empty = 0;
                        let _ = pause_account_time();
                    }
                } else {
                    empty = 0;
                }
                check_firewall_periodic(tick.is_multiple_of(150));
            }
            tick = tick.wrapping_add(1);
            thread::sleep(Duration::from_millis(200));
        }
    });

    println!("Leinux daemon running at http://{bind_addr}");
    for incoming in listener.incoming() {
        if SHUTDOWN_REQUESTED.load(Ordering::SeqCst) {
            break;
        }
        if let Ok(stream) = incoming {
            let _ = tx.try_send(stream);
        }
    }
    let cfg = load_account_config();
    if (!cfg.account_token.trim().is_empty() || !resolve_p_token(&cfg).is_empty()) && cfg.auto_pause_on_stop {
        let _ = pause_account_time();
    }
}
