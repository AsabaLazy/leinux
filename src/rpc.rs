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
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::Duration;

fn account_file() -> PathBuf {
    state_dir().join("account.json")
}

struct AccountCache {
    path: PathBuf,
    sig: (u64, u64),
    cfg: AccountConfig,
}

fn account_cache() -> &'static Mutex<Option<AccountCache>> {
    static CACHE: OnceLock<Mutex<Option<AccountCache>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn core_ws_pool() -> &'static Mutex<Option<WsClient>> {
    static WS: OnceLock<Mutex<Option<WsClient>>> = OnceLock::new();
    WS.get_or_init(|| Mutex::new(None))
}

fn file_sig(path: &PathBuf) -> (u64, u64) {
    fs::metadata(path)
        .map(|m| (m.mtime_nsec() as u64, m.len()))
        .unwrap_or((0, 0))
}

pub fn load_account_config() -> AccountConfig {
    let path = account_file();
    let sig = file_sig(&path);
    if let Ok(guard) = account_cache().lock() {
        if let Some(cached) = guard.as_ref() {
            if cached.path == path && cached.sig == sig {
                return cached.cfg.clone();
            }
        }
    }
    let cfg: AccountConfig = read_json_or_default(&path);
    if let Ok(mut guard) = account_cache().lock() {
        *guard = Some(AccountCache {
            path,
            sig,
            cfg: cfg.clone(),
        });
    }
    cfg
}

pub fn save_account_config(cfg: &AccountConfig) {
    let path = account_file();
    write_json_atomic(&path, cfg, true, Some(0o600));
    let sig = file_sig(&path);
    if let Ok(mut guard) = account_cache().lock() {
        *guard = Some(AccountCache {
            path,
            sig,
            cfg: cfg.clone(),
        });
    }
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

fn escape_curl_cfg(val: &str) -> String {
    let mut out = String::with_capacity(val.len() + 8);
    for ch in val.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out
}

/// Executes curl reading URL, headers, and body from stdin (`--config -`)
/// so tokens never appear in `/proc/<pid>/cmdline`.
pub fn curl_json(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
    timeout_secs: u64,
) -> Result<Value, String> {
    let mut cfg = format!("url = \"{}\"\nrequest = \"{}\"\n", escape_curl_cfg(url), method);
    for (k, v) in headers {
        cfg.push_str(&format!("header = \"{}: {}\"\n", escape_curl_cfg(k), escape_curl_cfg(v)));
    }
    if let Some(b) = body {
        cfg.push_str(&format!("data-raw = \"{}\"\n", escape_curl_cfg(b)));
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
    let mask_key: [u8; 4] = [0x37, 0xfa, 0x21, 0x3d];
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
    frame.extend_from_slice(&mask_key);
    for (i, &b) in payload.iter().enumerate() {
        frame.push(b ^ mask_key[i & 3]);
    }
    sock.write_all(&frame).map_err(|e| e.to_string())
}

pub struct WsClient {
    sock: TcpStream,
    reader: BufReader<TcpStream>,
}

impl WsClient {
    pub fn connect(host: &str, port: u16, path: &str, timeout_ms: u64) -> Result<Self, String> {
        let addr: SocketAddr = format!("{host}:{port}")
            .parse()
            .map_err(|e| format!("Invalid address: {e}"))?;
        let timeout = Duration::from_millis(timeout_ms);
        let mut sock = TcpStream::connect_timeout(&addr, timeout).map_err(|e| e.to_string())?;
        let _ = sock.set_nodelay(true);
        let _ = sock.set_read_timeout(Some(timeout));
        let _ = sock.set_write_timeout(Some(timeout));

        let handshake = format!(
            "GET {path} HTTP/1.1\r\n\
             Host: {host}:{port}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        );
        sock.write_all(handshake.as_bytes()).map_err(|e| e.to_string())?;

        let mut reader = BufReader::with_capacity(4096, sock.try_clone().map_err(|e| e.to_string())?);
        let mut status_line = String::new();
        reader.read_line(&mut status_line).map_err(|e| e.to_string())?;
        if !status_line.contains("101") {
            return Err(format!("WebSocket handshake rejected: {}", status_line.trim()));
        }
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).map_err(|e| e.to_string())?;
            if n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
        }
        Ok(Self { sock, reader })
    }

    pub fn set_timeout(&self, timeout_ms: u64) {
        let timeout = Some(Duration::from_millis(timeout_ms));
        let _ = self.sock.set_read_timeout(timeout);
        let _ = self.sock.set_write_timeout(timeout);
    }

    pub fn call(&mut self, payload: &Value) -> Result<Value, String> {
        let bytes = serde_json::to_vec(payload).map_err(|e| e.to_string())?;
        write_ws_frame(&mut self.sock, 0x1, &bytes)?;
        let expected_id = payload.get("id");
        let mut msg_buf: Vec<u8> = Vec::new();
        let mut in_frag = false;

        loop {
            let mut hdr = [0u8; 2];
            self.reader.read_exact(&mut hdr).map_err(|e| e.to_string())?;
            let fin = (hdr[0] & 0x80) != 0;
            let opcode = hdr[0] & 0x0f;
            let masked = (hdr[1] & 0x80) != 0;
            let mut r_len = (hdr[1] & 0x7f) as usize;
            if r_len == 126 {
                let mut b = [0u8; 2];
                self.reader.read_exact(&mut b).map_err(|e| e.to_string())?;
                r_len = u16::from_be_bytes(b) as usize;
            } else if r_len == 127 {
                let mut b = [0u8; 8];
                self.reader.read_exact(&mut b).map_err(|e| e.to_string())?;
                r_len = u64::from_be_bytes(b) as usize;
            }
            let mut srv_mask = [0u8; 4];
            if masked {
                self.reader.read_exact(&mut srv_mask).map_err(|e| e.to_string())?;
            }
            let mut data = vec![0u8; r_len.min(4 * 1024 * 1024)];
            self.reader.read_exact(&mut data).map_err(|e| e.to_string())?;
            if masked {
                for (i, b) in data.iter_mut().enumerate() {
                    *b ^= srv_mask[i % 4];
                }
            }
            match opcode {
                0x8 => return Err("WebSocket closed by server".to_string()),
                0x9 => {
                    let _ = write_ws_frame(&mut self.sock, 0xA, &data);
                }
                0xA => continue,
                0x0 if in_frag => {
                    msg_buf.extend_from_slice(&data);
                    if !fin {
                        continue;
                    }
                    in_frag = false;
                    let val: Value = serde_json::from_slice(&msg_buf).map_err(|e| e.to_string())?;
                    msg_buf.clear();
                    if expected_id.is_some_and(|id| val.get("id") != Some(id)) {
                        continue;
                    }
                    return Ok(val);
                }
                _ => {
                    if !fin {
                        msg_buf.clear();
                        msg_buf.extend_from_slice(&data);
                        in_frag = true;
                        continue;
                    }
                    let val: Value = serde_json::from_slice(&data).map_err(|e| e.to_string())?;
                    if expected_id.is_some_and(|id| val.get("id") != Some(id)) {
                        continue;
                    }
                    return Ok(val);
                }
            }
        }
    }
}

pub fn ws_rpc_call(host: &str, port: u16, path: &str, payload: &Value, timeout_ms: u64) -> Result<Value, String> {
    WsClient::connect(host, port, path, timeout_ms)?.call(payload)
}

pub fn core_rpc(cmd: &str, data: Value, timeout_ms: u64) -> Result<Value, String> {
    let req = json!({
        "cmd": cmd,
        "tag": "leinux",
        "sn": "",
        "cli": "leinux",
        "code": 0,
        "err": "",
        "data": data,
    });
    if let Ok(mut guard) = core_ws_pool().lock() {
        if let Some(client) = guard.as_mut() {
            client.set_timeout(timeout_ms);
            if let Ok(resp) = client.call(&req) {
                return Ok(resp);
            }
            *guard = None;
        }
        let mut fresh = WsClient::connect("127.0.0.1", 5588, "/ws", timeout_ms)?;
        let resp = fresh.call(&req)?;
        *guard = Some(fresh);
        return Ok(resp);
    }
    ws_rpc_call("127.0.0.1", 5588, "/ws", &req, timeout_ms)
}

fn unwrap_ws_data(resp: &Value) -> Value {
    resp["data"]
        .as_str()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .unwrap_or_else(|| resp["data"].clone())
}

pub fn query_active_acc_state(token: &str) -> ActiveAccState {
    if token.trim().is_empty() {
        return ActiveAccState::default();
    }
    let Ok(dev_resp) = core_rpc("GETDEVICELIST", json!({"token": token}), 1500) else {
        return ActiveAccState::default();
    };
    let d = unwrap_ws_data(&dev_resp);
    let list = d
        .as_array()
        .or_else(|| d["listGameDevices"]["list"].as_array())
        .or_else(|| d["list"].as_array());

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

    if let Ok(ainfo_resp) = core_rpc("GETACCINFO", json!({"token": token}), 1500) {
        let ainfo = unwrap_ws_data(&ainfo_resp);
        let obj = if ainfo["accInfo"].is_object() { &ainfo["accInfo"] } else { &ainfo };
        state.net_delay = obj["netDelay"].as_i64_lossy().unwrap_or(0);
        state.loss_rate = obj["lossRate"].as_str_lossy().unwrap_or_else(|| "0".to_string());
    }
    state
}

fn webapi_post(endpoint: &str, account_token: &str) -> Result<Value, String> {
    let url = format!("{WEBAPI_BASE}{endpoint}");
    let body = json!({
        "account_token": account_token,
        "lang": "zh_CN",
        "os_type": 4,
        "region_code": 1,
    })
    .to_string();

    let headers = [
        ("Content-Type", "application/json"),
        ("Origin", "https://www.leigod.com"),
        ("Referer", "https://www.leigod.com/"),
        (
            "User-Agent",
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
        ),
    ];
    curl_json("POST", &url, &headers, Some(&body), 6)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExchangedWebToken {
    pub account_token: String,
    pub user_id: String,
    pub app_id: String,
    pub req_channel: String,
}

fn channel_candidates(preferred_app_id: &str, preferred_req_channel: &str) -> Vec<(String, String)> {
    let mut out = Vec::with_capacity(3);
    let mut push_unique = |aid: &str, ch: &str| {
        let aid = aid.trim();
        let ch = ch.trim();
        if !aid.is_empty() && !ch.is_empty() && !out.iter().any(|(a, c)| a == aid && c == ch) {
            out.push((aid.to_string(), ch.to_string()));
        }
    };
    push_unique(preferred_app_id, preferred_req_channel);
    push_unique(WEB_APP_ID, WEB_REQ_CHANNEL);
    push_unique(APP_ID, MOBILE_REQ_CHANNEL);
    out
}

fn exchange_via_passport_sign(
    p_token: &str,
    app_id: &str,
    req_channel: &str,
) -> Result<ExchangedWebToken, String> {
    let mut headers = vec![
        ("Content-Type", "application/json"),
        ("token", p_token),
        ("appId", app_id),
        ("reqChannel", req_channel),
        ("busiType", BUSI_TYPE),
    ];
    if req_channel == MOBILE_REQ_CHANNEL {
        headers.push(("version", "600"));
        headers.push(("platform", "2"));
    }

    let d1 = curl_json(
        "POST",
        "https://opapi.xxghh.biz/u-mobile/getSpeedWebTokenSign",
        &headers,
        Some("{}"),
        6,
    )?;
    let Some(ret_obj) = d1["retData"].as_object() else {
        let code = d1["retCode"].as_str().unwrap_or("");
        let msg = d1["retMsg"].as_str().unwrap_or("missing retData");
        return Err(format!("getSpeedWebTokenSign(ch={req_channel}) failed: {code} {msg}"));
    };
    let uid = ret_obj.get("user_id").and_then(Value::as_str_lossy).unwrap_or_default();

    let clean_body: Map<String, Value> = ret_obj
        .iter()
        .filter(|(_, v)| !v.is_null())
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    let d2 = curl_json(
        "POST",
        "https://webapi.xxghh.biz/passport/web/token",
        &[("Content-Type", "application/json")],
        Some(&Value::Object(clean_body).to_string()),
        6,
    )?;
    let acct_tok = d2["data"]["account_token"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            let code = d2["code"].as_i64().unwrap_or(-1);
            let msg = d2["msg"].as_str().unwrap_or("missing account_token");
            format!("passport/web/token(ch={req_channel}) failed: {code} {msg}")
        })?;
    Ok(ExchangedWebToken {
        account_token: acct_tok.to_string(),
        user_id: uid,
        app_id: app_id.to_string(),
        req_channel: req_channel.to_string(),
    })
}

fn exchange_via_one_login_jwt(
    p_token: &str,
    app_id: &str,
    req_channel: &str,
) -> Result<ExchangedWebToken, String> {
    let headers = [
        ("Content-Type", "application/json"),
        ("token", p_token),
        ("appId", app_id),
        ("reqChannel", req_channel),
        ("busiType", BUSI_TYPE),
    ];
    let d1 = curl_json(
        "POST",
        "https://opapi.xxghh.biz/u-mobile/nn/findOneLoginToken",
        &headers,
        Some("{}"),
        6,
    )?;
    let Some(ret_obj) = d1["retData"].as_object() else {
        let code = d1["retCode"].as_str().unwrap_or("");
        let msg = d1["retMsg"].as_str().unwrap_or("missing retData");
        return Err(format!("findOneLoginToken(ch={req_channel}) failed: {code} {msg}"));
    };
    let jwt = ret_obj
        .get("jwtToken")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("findOneLoginToken(ch={req_channel}) missing jwtToken"))?;
    let uid = ret_obj
        .get("userId")
        .or_else(|| ret_obj.get("user_id"))
        .and_then(Value::as_str_lossy)
        .unwrap_or_default();

    let body = json!({
        "token_channel": "nn",
        "token": jwt,
        "lang": "zh_CN",
        "region_code": 1,
        "src_channel": "nnMobile",
    })
    .to_string();
    let d2 = curl_json(
        "POST",
        &format!("{WEBAPI_BASE}/api/user/login/token"),
        &[("Content-Type", "application/json")],
        Some(&body),
        6,
    )?;
    let acct_tok = d2["data"]["account_token"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            let code = d2["code"].as_i64().unwrap_or(-1);
            let msg = d2["msg"].as_str().unwrap_or("missing account_token");
            format!("api/user/login/token(ch={req_channel}) failed: {code} {msg}")
        })?;
    Ok(ExchangedWebToken {
        account_token: acct_tok.to_string(),
        user_id: uid,
        app_id: app_id.to_string(),
        req_channel: req_channel.to_string(),
    })
}

pub fn exchange_ptoken_for_web_token(
    p_token: &str,
    preferred_app_id: &str,
    preferred_req_channel: &str,
) -> Option<ExchangedWebToken> {
    let p_token = p_token.trim();
    if p_token.is_empty() {
        return None;
    }
    let mut last_err = String::new();
    for (app_id, req_channel) in channel_candidates(preferred_app_id, preferred_req_channel) {
        match exchange_via_passport_sign(p_token, &app_id, &req_channel) {
            Ok(ex) => return Some(ex),
            Err(e) => last_err = e,
        }
        if req_channel == WEB_REQ_CHANNEL {
            match exchange_via_one_login_jwt(p_token, &app_id, &req_channel) {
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

pub fn ensure_router_bound(
    p_token: &str,
    user_id: &str,
    app_id: &str,
    req_channel: &str,
    force: bool,
) -> bool {
    let p_token = p_token.trim();
    if p_token.is_empty() {
        return false;
    }
    let ini = read_ini_values();
    let same_user = user_id.trim().is_empty() || ini.user_id == user_id.trim();
    if !force && same_user && !ini.rtoken.is_empty() && !ini.rtoken.starts_with('<') {
        return true;
    }
    let (uid, resolved_app_id, resolved_channel) = if !user_id.trim().is_empty() {
        (user_id.trim().to_string(), app_id.trim().to_string(), req_channel.trim().to_string())
    } else if !ini.user_id.is_empty() {
        (ini.user_id, app_id.trim().to_string(), req_channel.trim().to_string())
    } else if let Some(ex) = exchange_ptoken_for_web_token(p_token, app_id, req_channel) {
        (ex.user_id, ex.app_id, ex.req_channel)
    } else {
        return false;
    };

    let sn = read_device_mac();
    for (aid, ch) in channel_candidates(&resolved_app_id, &resolved_channel) {
        let req = json!({
            "cmd": "newBindRouter",
            "tag": "leinux-auto-bind",
            "sn": sn,
            "data": {
                "captcha": "",
                "appId": aid,
                "reqChannel": ch,
                "pToken": p_token,
                "checkUrl": "https://opapi1.xxghh.biz/speed",
                "userId": uid,
                "bindCode": "",
            }
        });
        match ws_rpc_call("127.0.0.1", 5588, "/ws", &req, 6000) {
            Ok(res) if res["code"].as_i64() == Some(0) => return true,
            Ok(res) => eprintln!(
                "leinux: newBindRouter(ch={ch}) rejected: code={} err={}",
                res["code"],
                res["err"].as_str().unwrap_or("")
            ),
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
        return Err("请先登录雷神账号或填入 Token".to_string());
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

fn gateway_dns_label() -> String {
    let gw = detect_gateway_ip();
    if gw.is_empty() { "223.5.5.5:53".to_string() } else { format!("{gw}:53") }
}

fn mask_token_hint(tok: &str) -> String {
    let chars: Vec<char> = tok.trim().chars().collect();
    if chars.len() >= 8 {
        let head: String = chars[..4].iter().collect();
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("{head}••••••••{tail}")
    } else if chars.is_empty() {
        String::new()
    } else {
        "••••••••".to_string()
    }
}

pub fn fetch_account_snapshot() -> AccountSnapshot {
    let cfg = load_account_config();
    let p_tok = resolve_p_token(&cfg);
    let detected_gateway_dns = gateway_dns_label();
    let raw_tok = if !p_tok.is_empty() { p_tok.as_str() } else { cfg.account_token.trim() };
    let configured = !raw_tok.is_empty();

    if !configured {
        return AccountSnapshot {
            configured: false,
            valid: false,
            paused: true,
            sub_text: "未配置 Token".to_string(),
            auto_pause_on_stop: cfg.auto_pause_on_stop,
            custom_dns: cfg.custom_dns,
            detected_gateway_dns,
            ..Default::default()
        };
    }

    let token_hint = mask_token_hint(raw_tok);
    match webapi_post_with_auto_renew("/api/user/info") {
        Ok(res) if res["code"].as_i64() == Some(0) && res["data"].is_object() => {
            let d = &res["data"];
            let paused = d["pause_status_id"].as_i64_lossy().unwrap_or(1) == 1;
            let sec = d["expiry_time_samp"]
                .as_i64_lossy()
                .or_else(|| d["user_pause_time"].as_i64_lossy())
                .unwrap_or(0);
            let sub_text = d["nickname"]
                .as_str()
                .or_else(|| d["mobile"].as_str())
                .unwrap_or("已认证")
                .to_string();
            AccountSnapshot {
                configured: true,
                valid: true,
                token_hint,
                paused,
                hours: sec / 3600,
                mins: (sec % 3600) / 60,
                sub_text,
                auto_pause_on_stop: cfg.auto_pause_on_stop,
                custom_dns: cfg.custom_dns,
                detected_gateway_dns,
            }
        }
        Ok(res) => {
            eprintln!(
                "leinux: /api/user/info rejected: code={} msg={}",
                res["code"],
                res["msg"].as_str().unwrap_or("")
            );
            AccountSnapshot {
                configured: true,
                valid: false,
                token_hint,
                paused: true,
                sub_text: "Token 已过期".to_string(),
                auto_pause_on_stop: cfg.auto_pause_on_stop,
                custom_dns: cfg.custom_dns,
                detected_gateway_dns,
                ..Default::default()
            }
        }
        Err(e) => {
            eprintln!("leinux: /api/user/info failed: {e}");
            AccountSnapshot {
                configured: true,
                valid: false,
                token_hint,
                paused: true,
                sub_text: "Token 已过期".to_string(),
                auto_pause_on_stop: cfg.auto_pause_on_stop,
                custom_dns: cfg.custom_dns,
                detected_gateway_dns,
                ..Default::default()
            }
        }
    }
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
        return json!({
            "code": 0,
            "local_only": true,
            "msg": "已停止本地加速（未配置官网 Token，未暂停官网时长）"
        });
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
        assert_eq!(
            channel_candidates("", ""),
            vec![
                (WEB_APP_ID.to_string(), WEB_REQ_CHANNEL.to_string()),
                (APP_ID.to_string(), MOBILE_REQ_CHANNEL.to_string()),
            ]
        );
        assert_eq!(
            channel_candidates(APP_ID, MOBILE_REQ_CHANNEL),
            vec![
                (APP_ID.to_string(), MOBILE_REQ_CHANNEL.to_string()),
                (WEB_APP_ID.to_string(), WEB_REQ_CHANNEL.to_string()),
            ]
        );
        assert_eq!(
            channel_candidates(WEB_APP_ID, WEB_REQ_CHANNEL),
            vec![
                (WEB_APP_ID.to_string(), WEB_REQ_CHANNEL.to_string()),
                (APP_ID.to_string(), MOBILE_REQ_CHANNEL.to_string()),
            ]
        );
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
