use crate::net::{
    detect_gateway_ip, flush_dns_cache, has_active_tun, install_mangle_guard, read_device_mac,
    read_ini_values, read_json_or_default, remove_mangle_guard, run_cleanup_net, set_scoped_mode,
    set_stop_enforced, state_dir, write_json_atomic,
};
use crate::profiles::cached_profile_p_token;
use crate::types::{
    AccountConfig, AccountSnapshot, ActiveAccState, ValueExt, APP_ID, BUSI_TYPE,
    MOBILE_REQ_CHANNEL, WEBAPI_BASE, WEB_APP_ID, WEB_REQ_CHANNEL,
};
use serde_json::{json, Map, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::Duration;

fn account_file() -> PathBuf {
    state_dir().join("account.json")
}

fn core_ws_pool() -> &'static Mutex<Option<WsClient>> {
    static WS: OnceLock<Mutex<Option<WsClient>>> = OnceLock::new();
    WS.get_or_init(|| Mutex::new(None))
}

pub fn load_account_config() -> AccountConfig {
    read_json_or_default(&account_file())
}

pub fn save_account_config(cfg: &AccountConfig) {
    write_json_atomic(&account_file(), cfg, true, Some(0o600));
}

pub fn is_valid_ptoken(tok: &str) -> bool {
    let t = tok.trim();
    t.len() == 32 && t.chars().all(|c| c.is_ascii_hexdigit())
}

pub fn resolve_p_token(cfg: &AccountConfig) -> String {
    if is_valid_ptoken(&cfg.p_token) {
        cfg.p_token.trim().to_string()
    } else {
        cached_profile_p_token()
    }
}

fn esc(val: &str) -> String {
    val.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n").replace('\r', "\\r")
}

/// Executes curl via stdin (`--config -`) so tokens never appear in `/proc/<pid>/cmdline`.
pub fn curl_json(method: &str, url: &str, headers: &[(&str, &str)], body: Option<&str>, timeout_secs: u64) -> Result<Value, String> {
    let mut cfg = format!("url = \"{}\"\nrequest = \"{method}\"\n", esc(url));
    for (k, v) in headers {
        cfg.push_str(&format!("header = \"{}: {}\"\n", esc(k), esc(v)));
    }
    if let Some(b) = body {
        cfg.push_str(&format!("data-raw = \"{}\"\n", esc(b)));
    }
    let mut child = Command::new("curl")
        .args(["-fsSL", "--max-time", &timeout_secs.to_string(), "--config", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(cfg.as_bytes());
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())
}

fn write_ws_frame(sock: &mut TcpStream, opcode: u8, payload: &[u8]) -> Result<(), String> {
    const MASK: [u8; 4] = [0x37, 0xfa, 0x21, 0x3d];
    let len = payload.len();
    let mut frame = Vec::with_capacity(len + 14);
    frame.push(0x80 | (opcode & 0x0f));
    if len < 126 {
        frame.push(0x80 | (len as u8));
    } else if len < 65536 {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(len as u64).to_be_bytes());
    }
    frame.extend_from_slice(&MASK);
    frame.extend(payload.iter().enumerate().map(|(i, &b)| b ^ MASK[i & 3]));
    sock.write_all(&frame).map_err(|e| e.to_string())
}

pub struct WsClient {
    sock: TcpStream,
    reader: BufReader<TcpStream>,
}

impl WsClient {
    pub fn connect(host: &str, port: u16, path: &str, timeout_ms: u64) -> Result<Self, String> {
        let addr: SocketAddr = format!("{host}:{port}").parse().map_err(|e| format!("Invalid address: {e}"))?;
        let t = Duration::from_millis(timeout_ms);
        let mut sock = TcpStream::connect_timeout(&addr, t).map_err(|e| e.to_string())?;
        let _ = sock.set_nodelay(true);
        let _ = sock.set_read_timeout(Some(t));
        let _ = sock.set_write_timeout(Some(t));

        let hs = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nUpgrade: websocket\r\n\
             Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        sock.write_all(hs.as_bytes()).map_err(|e| e.to_string())?;
        let mut reader = BufReader::with_capacity(4096, sock.try_clone().map_err(|e| e.to_string())?);
        let mut line = String::new();
        reader.read_line(&mut line).map_err(|e| e.to_string())?;
        if !line.contains("101") {
            return Err(format!("WebSocket handshake rejected: {}", line.trim()));
        }
        loop {
            line.clear();
            if reader.read_line(&mut line).map_err(|e| e.to_string())? == 0 || matches!(line.as_str(), "\r\n" | "\n") {
                break;
            }
        }
        Ok(Self { sock, reader })
    }

    pub fn set_timeout(&self, timeout_ms: u64) {
        let t = Some(Duration::from_millis(timeout_ms));
        let _ = self.sock.set_read_timeout(t);
        let _ = self.sock.set_write_timeout(t);
    }

    fn read_bytes<const N: usize>(&mut self) -> Result<[u8; N], String> {
        let mut buf = [0u8; N];
        self.reader.read_exact(&mut buf).map_err(|e| e.to_string())?;
        Ok(buf)
    }

    pub fn call(&mut self, payload: &Value) -> Result<Value, String> {
        write_ws_frame(&mut self.sock, 0x1, &serde_json::to_vec(payload).map_err(|e| e.to_string())?)?;
        let expected_id = payload.get("id");
        let (mut frag, mut in_frag) = (Vec::new(), false);
        loop {
            let hdr = self.read_bytes::<2>()?;
            let (fin, opcode, masked) = ((hdr[0] & 0x80) != 0, hdr[0] & 0x0f, (hdr[1] & 0x80) != 0);
            let r_len = match hdr[1] & 0x7f {
                126 => u16::from_be_bytes(self.read_bytes::<2>()?) as usize,
                127 => u64::from_be_bytes(self.read_bytes::<8>()?) as usize,
                n => n as usize,
            };
            let mask = if masked { Some(self.read_bytes::<4>()?) } else { None };
            let mut data = vec![0u8; r_len.min(4 * 1024 * 1024)];
            self.reader.read_exact(&mut data).map_err(|e| e.to_string())?;
            if let Some(m) = mask {
                for (i, b) in data.iter_mut().enumerate() {
                    *b ^= m[i & 3];
                }
            }
            match opcode {
                0x8 => return Err("WebSocket closed by server".to_string()),
                0x9 => {
                    let _ = write_ws_frame(&mut self.sock, 0xA, &data);
                }
                0xA => continue,
                0x0 if !in_frag => continue,
                _ => {
                    if opcode != 0x0 {
                        frag.clear();
                    }
                    let slice: &[u8] = if !fin || in_frag {
                        frag.extend_from_slice(&data);
                        in_frag = !fin;
                        if !fin {
                            continue;
                        }
                        &frag
                    } else {
                        &data
                    };
                    let val: Value = serde_json::from_slice(slice).map_err(|e| e.to_string())?;
                    if expected_id.is_none_or(|id| val.get("id") == Some(id)) {
                        return Ok(val);
                    }
                }
            }
        }
    }
}

pub fn core_rpc(cmd: &str, data: Value, timeout_ms: u64) -> Result<Value, String> {
    let req = json!({"cmd": cmd, "tag": "leinux", "sn": "", "cli": "leinux", "code": 0, "err": "", "data": data});
    if let Ok(mut g) = core_ws_pool().lock() {
        if let Some(c) = g.as_mut() {
            c.set_timeout(timeout_ms);
            if let Ok(resp) = c.call(&req) {
                return Ok(resp);
            }
            *g = None;
        }
        let mut fresh = WsClient::connect("127.0.0.1", 5588, "/ws", timeout_ms)?;
        let resp = fresh.call(&req)?;
        *g = Some(fresh);
        return Ok(resp);
    }
    WsClient::connect("127.0.0.1", 5588, "/ws", timeout_ms)?.call(&req)
}

fn unwrap_ws_data(resp: &Value) -> Value {
    resp["data"].as_str().and_then(|s| serde_json::from_str(s).ok()).unwrap_or_else(|| resp["data"].clone())
}

pub fn query_active_acc_state(token: &str) -> ActiveAccState {
    if token.trim().is_empty() {
        return ActiveAccState::default();
    }
    let Ok(dev_resp) = core_rpc("GETDEVICELIST", json!({"token": token}), 1500) else {
        return ActiveAccState::default();
    };
    let d = unwrap_ws_data(&dev_resp);
    let list = d.as_array().or_else(|| d["listGameDevices"]["list"].as_array()).or_else(|| d["list"].as_array());
    let Some(active) = list.and_then(|arr| {
        arr.iter().find(|x| {
            x["accState"].as_i64_lossy() == Some(1)
                || x["accState"].as_str() == Some("started")
                || x["state"].as_i64_lossy() == Some(1)
        })
    }) else {
        return ActiveAccState::default();
    };

    let mut state = ActiveAccState {
        is_accelerating: true,
        active_area: active["area"].as_str().unwrap_or("hk").to_lowercase(),
        ..Default::default()
    };
    if let Ok(resp) = core_rpc("GETACCINFO", json!({"token": token}), 1500) {
        let a = unwrap_ws_data(&resp);
        let obj = if a["accInfo"].is_object() { &a["accInfo"] } else { &a };
        state.net_delay = obj["netDelay"].as_i64_lossy().unwrap_or(0);
        state.loss_rate = obj["lossRate"].as_str_lossy().unwrap_or_else(|| "0".into());
    }
    state
}

fn webapi_post(endpoint: &str, account_token: &str) -> Result<Value, String> {
    let body = json!({"account_token": account_token, "lang": "zh_CN", "os_type": 4, "region_code": 1}).to_string();
    let headers = [
        ("Content-Type", "application/json"),
        ("Origin", "https://www.leigod.com"),
        ("Referer", "https://www.leigod.com/"),
        ("User-Agent", "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/131.0.0.0 Safari/537.36"),
    ];
    curl_json("POST", &format!("{WEBAPI_BASE}{endpoint}"), &headers, Some(&body), 6)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExchangedWebToken {
    pub account_token: String,
    pub user_id: String,
    pub app_id: String,
    pub req_channel: String,
}

fn channel_candidates(pref_aid: &str, pref_ch: &str) -> Vec<(String, String)> {
    let mut out = Vec::with_capacity(3);
    for (a, c) in [(pref_aid, pref_ch), (WEB_APP_ID, WEB_REQ_CHANNEL), (APP_ID, MOBILE_REQ_CHANNEL)] {
        let (a, c) = (a.trim(), c.trim());
        if !a.is_empty() && !c.is_empty() && !out.iter().any(|(oa, oc)| oa == a && oc == c) {
            out.push((a.to_string(), c.to_string()));
        }
    }
    out
}

fn exchange_token_step(p_token: &str, app_id: &str, ch: &str, one_login: bool) -> Result<ExchangedWebToken, String> {
    let mut headers = vec![
        ("Content-Type", "application/json"), ("token", p_token),
        ("appId", app_id), ("reqChannel", ch), ("busiType", BUSI_TYPE),
    ];
    if !one_login && ch == MOBILE_REQ_CHANNEL {
        headers.extend([("version", "600"), ("platform", "2")]);
    }
    let op_url = if one_login {
        "https://opapi.xxghh.biz/u-mobile/nn/findOneLoginToken"
    } else {
        "https://opapi.xxghh.biz/u-mobile/getSpeedWebTokenSign"
    };
    let d1 = curl_json("POST", op_url, &headers, Some("{}"), 6)?;
    let ret = d1["retData"].as_object().ok_or_else(|| format!("opapi(ch={ch}) failed: {} {}", d1["retCode"], d1["retMsg"]))?;
    let uid = ret.get("userId").or_else(|| ret.get("user_id")).and_then(Value::as_str_lossy).unwrap_or_default();

    let (web_url, payload) = if one_login {
        let jwt = ret.get("jwtToken").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).ok_or("missing jwtToken")?;
        (format!("{WEBAPI_BASE}/api/user/login/token"), json!({"token_channel": "nn", "token": jwt, "lang": "zh_CN", "region_code": 1, "src_channel": "nnMobile"}).to_string())
    } else {
        let clean: Map<String, Value> = ret.iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k.clone(), v.clone())).collect();
        ("https://webapi.xxghh.biz/passport/web/token".into(), Value::Object(clean).to_string())
    };
    let d2 = curl_json("POST", &web_url, &[("Content-Type", "application/json")], Some(&payload), 6)?;
    let tok = d2["data"]["account_token"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("token exchange(ch={ch}) failed: {} {}", d2["code"], d2["msg"]))?;
    Ok(ExchangedWebToken { account_token: tok.into(), user_id: uid, app_id: app_id.into(), req_channel: ch.into() })
}

pub fn exchange_ptoken_for_web_token(p_token: &str, pref_aid: &str, pref_ch: &str) -> Option<ExchangedWebToken> {
    let p_token = p_token.trim();
    if p_token.is_empty() {
        return None;
    }
    let mut last_err = String::new();
    for (aid, ch) in channel_candidates(pref_aid, pref_ch) {
        for one_login in [false, true] {
            if one_login && ch != WEB_REQ_CHANNEL {
                continue;
            }
            match exchange_token_step(p_token, &aid, &ch, one_login) {
                Ok(ex) => return Some(ex),
                Err(e) => last_err = e,
            }
        }
    }
    if !last_err.is_empty() {
        eprintln!("leinux: web token exchange failed: {last_err}");
    }
    None
}

pub fn refresh_web_token(cfg: &mut AccountConfig, p_token: &str) -> Option<String> {
    let ex = exchange_ptoken_for_web_token(p_token, &cfg.app_id, &cfg.req_channel)?;
    cfg.account_token = ex.account_token.clone();
    cfg.p_token = p_token.trim().to_string();
    if !ex.user_id.is_empty() {
        cfg.user_id = ex.user_id;
    }
    cfg.app_id = ex.app_id;
    cfg.req_channel = ex.req_channel;
    Some(ex.account_token)
}

pub fn ensure_router_bound(p_token: &str, user_id: &str, app_id: &str, req_channel: &str, force: bool) -> bool {
    let p_token = p_token.trim();
    if p_token.is_empty() {
        return false;
    }
    let ini = read_ini_values();
    let same_user = user_id.trim().is_empty() || ini.user_id == user_id.trim();
    if !force && same_user && !ini.rtoken.is_empty() && !ini.rtoken.starts_with('<') {
        return true;
    }
    let (uid, aid_p, ch_p) = if !user_id.trim().is_empty() {
        (user_id.trim().to_string(), app_id.trim().to_string(), req_channel.trim().to_string())
    } else if !ini.user_id.is_empty() {
        (ini.user_id, app_id.trim().to_string(), req_channel.trim().to_string())
    } else if let Some(ex) = exchange_ptoken_for_web_token(p_token, app_id, req_channel) {
        (ex.user_id, ex.app_id, ex.req_channel)
    } else {
        return false;
    };

    let sn = read_device_mac();
    for (aid, ch) in channel_candidates(&aid_p, &ch_p) {
        let req = json!({
            "cmd": "newBindRouter", "tag": "leinux-auto-bind", "sn": sn,
            "data": {"captcha": "", "appId": aid, "reqChannel": ch, "pToken": p_token,
                     "checkUrl": "https://opapi1.xxghh.biz/speed", "userId": uid, "bindCode": ""}
        });
        match WsClient::connect("127.0.0.1", 5588, "/ws", 6000).and_then(|mut c| c.call(&req)) {
            Ok(res) if res["code"].as_i64() == Some(0) => return true,
            Ok(res) => eprintln!("leinux: newBindRouter(ch={ch}) rejected: {} {}", res["code"], res["err"]),
            Err(e) => eprintln!("leinux: newBindRouter(ch={ch}) ws error: {e}"),
        }
    }
    false
}

pub fn webapi_post_with_auto_renew(endpoint: &str) -> Result<Value, String> {
    let mut cfg = load_account_config();
    let p_tok = resolve_p_token(&cfg);
    let mut exchange_failed = false;

    if cfg.account_token.trim().is_empty() && !p_tok.is_empty() {
        if refresh_web_token(&mut cfg, &p_tok).is_some() {
            save_account_config(&cfg);
        } else {
            exchange_failed = true;
        }
    }
    if !p_tok.is_empty() && !exchange_failed {
        let _ = ensure_router_bound(&p_tok, &cfg.user_id, &cfg.app_id, &cfg.req_channel, false);
    }
    let acct_tok = cfg.account_token.trim().to_string();
    if acct_tok.is_empty() {
        return Err("请先登录雷神账号或填入 Token".into());
    }
    let first = webapi_post(endpoint, &acct_tok);
    if matches!(first, Ok(ref v) if v["code"].as_i64() == Some(0)) {
        return first;
    }
    if !p_tok.is_empty() {
        if let Some(new_tok) = refresh_web_token(&mut cfg, &p_tok) {
            save_account_config(&cfg);
            return webapi_post(endpoint, &new_tok);
        }
    }
    first
}

pub fn fetch_account_snapshot() -> AccountSnapshot {
    let cfg = load_account_config();
    let p_tok = resolve_p_token(&cfg);
    let gw = detect_gateway_ip();
    let raw = if !p_tok.is_empty() { p_tok.as_str() } else { cfg.account_token.trim() };
    let chars: Vec<char> = raw.chars().collect();
    let token_hint = if chars.len() >= 8 {
        format!("{}••••••••{}", chars[..4].iter().collect::<String>(), chars[chars.len() - 4..].iter().collect::<String>())
    } else if chars.is_empty() {
        String::new()
    } else {
        "••••••••".into()
    };

    let mut snap = AccountSnapshot {
        configured: !raw.is_empty(),
        token_hint,
        paused: true,
        sub_text: if raw.is_empty() { "未配置 Token" } else { "Token 已过期" }.into(),
        auto_pause_on_stop: cfg.auto_pause_on_stop,
        custom_dns: cfg.custom_dns,
        detected_gateway_dns: if gw.is_empty() { "223.5.5.5:53".into() } else { format!("{gw}:53") },
        ..Default::default()
    };
    if !snap.configured {
        return snap;
    }
    if let Ok(res) = webapi_post_with_auto_renew("/api/user/info") {
        if res["code"].as_i64() == Some(0) && res["data"].is_object() {
            let d = &res["data"];
            let sec = d["expiry_time_samp"].as_i64_lossy().or_else(|| d["user_pause_time"].as_i64_lossy()).unwrap_or(0);
            snap.valid = true;
            snap.paused = d["pause_status_id"].as_i64_lossy().unwrap_or(1) == 1;
            snap.hours = sec / 3600;
            snap.mins = (sec % 3600) / 60;
            snap.sub_text = d["nickname"].as_str().or_else(|| d["mobile"].as_str()).unwrap_or("已认证").into();
        }
    }
    snap
}

pub fn pause_account_time() -> Value {
    let ini = read_ini_values();
    if !ini.rtoken.is_empty() {
        install_mangle_guard();
        let _ = core_rpc("STOPACC", json!({"token": ini.rtoken, "catalogs": [2]}), 3000);
        for _ in 0..10 {
            if !has_active_tun() {
                break;
            }
            thread::sleep(Duration::from_millis(80));
        }
    }
    set_stop_enforced(true);
    set_scoped_mode(false);
    crate::profiles::clear_active_node_state();
    if has_active_tun() {
        run_cleanup_net();
    }
    remove_mangle_guard();
    flush_dns_cache();

    let cfg = load_account_config();
    if cfg.account_token.trim().is_empty() && resolve_p_token(&cfg).is_empty() {
        return json!({"code": 0, "local_only": true, "msg": "已停止本地加速（未配置官网 Token，未暂停官网时长）"});
    }
    webapi_post_with_auto_renew("/api/user/pause")
        .or_else(|_| {
            thread::sleep(Duration::from_millis(500));
            webapi_post_with_auto_renew("/api/user/pause")
        })
        .unwrap_or_else(|e| json!({"code": -1, "msg": e}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_channel_candidates_order_and_dedup() {
        let web = (WEB_APP_ID.to_string(), WEB_REQ_CHANNEL.to_string());
        let mob = (APP_ID.to_string(), MOBILE_REQ_CHANNEL.to_string());
        assert_eq!(channel_candidates("", ""), vec![web.clone(), mob.clone()]);
        assert_eq!(channel_candidates(APP_ID, MOBILE_REQ_CHANNEL), vec![mob.clone(), web.clone()]);
        assert_eq!(channel_candidates(WEB_APP_ID, WEB_REQ_CHANNEL), vec![web, mob]);
    }

    #[test]
    fn test_account_config_legacy_deserialize() {
        let legacy = r#"{"account_token":"abc","p_token":"220bee8af3a6452b94133051140e8da2","user_id":"123"}"#;
        let cfg: AccountConfig = serde_json::from_str(legacy).expect("deserialize legacy AccountConfig");
        assert_eq!(cfg.app_id, "");
        assert_eq!(cfg.req_channel, "");
        assert!(cfg.auto_pause_on_stop);
    }
}
