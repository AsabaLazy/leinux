use crate::net::{
    file_sig, read_ini_values, read_json_or_default, resolve_local_dns_list, state_dir,
    write_json_atomic,
};
use crate::rpc::{curl_json, is_valid_ptoken, load_account_config};
use crate::types::{
    canonical_geo_keys, format_region_continent, format_region_title, is_internal_geo_key,
    profile_sort_key, ProfileSummary, StoredProfile, APP_ID, BUSI_TYPE, FALLBACK_SIGN,
};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

type GeoPool = BTreeMap<String, BTreeSet<String>>;

#[derive(Default)]
struct ProfileCache {
    last_sig: [(u64, u64); 3],
    profiles: Vec<StoredProfile>,
    rev: u64,
}

#[derive(Default)]
struct NodeSelection {
    current: String,
    excluded: HashMap<String, Vec<String>>,
}

fn store() -> &'static Mutex<ProfileCache> {
    static STORE: OnceLock<Mutex<ProfileCache>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(ProfileCache { rev: 1, ..Default::default() }))
}

fn node_selection() -> &'static Mutex<NodeSelection> {
    static SEL: OnceLock<Mutex<NodeSelection>> = OnceLock::new();
    SEL.get_or_init(|| Mutex::new(NodeSelection::default()))
}

fn profiles_file() -> PathBuf {
    state_dir().join("saved_profiles.json")
}

fn cloud_geo_file() -> PathBuf {
    state_dir().join("cloud_geo.json")
}

pub fn invalidate_profile_cache() {
    if let Ok(mut g) = store().lock() {
        g.last_sig = [(0, 0); 3];
    }
}

pub fn cached_profile_p_token() -> String {
    let find_tok = |list: &[StoredProfile]| {
        list.iter()
            .filter_map(|p| p.conf["user"]["token"].as_str().map(str::trim))
            .find(|t| is_valid_ptoken(t))
            .map(str::to_string)
    };
    store()
        .lock()
        .ok()
        .and_then(|g| find_tok(&g.profiles))
        .or_else(|| find_tok(&read_json_or_default::<Vec<StoredProfile>>(&profiles_file())))
        .unwrap_or_default()
}

pub fn save_profiles(profiles: &[StoredProfile]) {
    write_json_atomic(&profiles_file(), &profiles, true, None);
    if let Ok(mut g) = store().lock() {
        g.profiles = profiles.to_vec();
        g.rev = g.rev.wrapping_add(1).max(1);
        g.last_sig = [(0, 0); 3];
    }
}

fn make_profile(area: &str, conf: Value, node_count: usize, catalog: i64, sub_catalog: i64) -> StoredProfile {
    let low = area.trim().to_lowercase();
    StoredProfile {
        summary: ProfileSummary {
            id: format!("region-{low}"),
            name: format_region_title(&low),
            continent: format_region_continent(&low).to_string(),
            catalog,
            sub_catalog,
            area: low,
            node_count,
        },
        conf,
    }
}

pub fn sanitize_acc_conf(conf_input: &Value, dns_list: &[String]) -> (Value, bool) {
    let mut parsed = match conf_input {
        Value::String(s) => serde_json::from_str(s).unwrap_or_else(|_| json!({})),
        other => other.clone(),
    };
    let mut modified = false;
    let mut set = |obj: &mut Map<String, Value>, k: &str, v: Value| {
        if obj.get(k) != Some(&v) {
            obj.insert(k.to_string(), v);
            modified = true;
        }
    };

    if let Some(report) = parsed.get_mut("report").and_then(Value::as_object_mut) {
        for (_, v) in report.iter_mut().filter(|(k, _)| k.as_str() != "heart") {
            if let Some(obj) = v.as_object_mut() {
                set(obj, "enable", Value::Bool(false));
                set(obj, "interval", json!(0));
                set(obj, "url", json!(""));
            }
        }
    }
    if let Some(obj) = parsed.get_mut("log").and_then(Value::as_object_mut) {
        set(obj, "level", json!("none"));
        set(obj, "outFile", Value::Bool(false));
    }
    if let Some(obj) = parsed.get_mut("limit").and_then(Value::as_object_mut) {
        for (k, min_kb) in [("play_kb", 8192), ("down_kb", 8192), ("up_kb", 8192), ("data_kb", 16384)] {
            if obj.get(k).and_then(Value::as_i64).unwrap_or(0) < min_kb {
                set(obj, k, json!(min_kb));
            }
        }
    }
    if let Some(obj) = parsed.get_mut("ipdata").and_then(Value::as_object_mut) {
        set(obj, "path", json!("/opt/leigod/config/ipdatacloud_country.xdb"));
    }
    if let Some(obj) = parsed.get_mut("server").and_then(Value::as_object_mut) {
        set(obj, "dns", json!(dns_list));
    }
    if let Some(obj) = parsed.get_mut("game").and_then(Value::as_object_mut) {
        set(obj, "dyn_line", Value::Bool(false));
    }
    if let Some(obj) = parsed.as_object_mut() {
        set(obj, "rules", json!([{"host": ["geo:cn"], "serv": ["direct"]}]));
    }
    (parsed, modified)
}

fn minimal_region_geo(area: &str, uris: &[String]) -> Value {
    let mut m = Map::from_iter([("cn".to_string(), json!(["direct"]))]);
    let arr = Value::Array(uris.iter().map(|u| json!(u)).collect());
    for key in canonical_geo_keys(area) {
        m.insert(key, arr.clone());
    }
    Value::Object(m)
}

fn merge_geo<'a>(pool: &mut GeoPool, entries: impl Iterator<Item = (&'a str, Vec<String>)>) -> bool {
    let mut dirty = false;
    for (k, uris) in entries {
        let low = k.trim().to_lowercase();
        if is_internal_geo_key(&low) {
            continue;
        }
        let set = pool.entry(low).or_default();
        for u in uris.into_iter().filter(|u| !u.is_empty() && u != "direct") {
            dirty |= set.insert(u);
        }
    }
    dirty
}

pub fn consolidate_regional_profiles(profiles: Vec<StoredProfile>, extra_geo: Option<GeoPool>) -> (Vec<StoredProfile>, bool) {
    let dns_list = resolve_local_dns_list(&load_account_config().custom_dns);
    let prev_order: Vec<String> = profiles.iter().map(|p| p.summary.area.clone()).collect();
    let mut geo_pool: GeoPool = read_json_or_default(&cloud_geo_file());
    let mut geo_dirty = extra_geo
        .as_ref()
        .is_some_and(|ex| merge_geo(&mut geo_pool, ex.iter().map(|(k, v)| (k.as_str(), v.iter().cloned().collect()))));

    let mut by_area: BTreeMap<String, StoredProfile> = BTreeMap::new();
    let mut nodes_by_area: BTreeMap<String, BTreeMap<String, Value>> = BTreeMap::new();
    let mut changed = false;

    for p in profiles {
        let area = p.summary.area.trim().to_lowercase();
        if is_internal_geo_key(&area) {
            changed = true;
            continue;
        }
        let (conf, was_mod) = sanitize_acc_conf(&p.conf, &dns_list);
        if let Some(srv_geo) = conf["server"]["geo"].as_object() {
            geo_dirty |= merge_geo(
                &mut geo_pool,
                srv_geo.iter().filter_map(|(k, v)| {
                    Some((k.as_str(), v.as_array()?.iter().filter_map(|u| u.as_str().map(str::to_string)).collect()))
                }),
            );
        }
        let area_nodes = nodes_by_area.entry(area.clone()).or_default();
        for n in conf["server"]["allNode"].as_array().into_iter().flatten() {
            let Some(uri) = n["node"].as_str() else { continue };
            let sign = n["speed_sign"].as_str().unwrap_or(FALLBACK_SIGN);
            if area_nodes.get(uri).is_none_or(|o| o["speed_sign"].as_str() == Some(FALLBACK_SIGN) && sign != FALLBACK_SIGN) {
                area_nodes.insert(uri.to_string(), json!({"node": uri, "ping": n["ping"].as_i64().unwrap_or(20), "speed_sign": sign}));
            }
        }
        let nc = conf["server"]["allNode"].as_array().map_or(0, Vec::len);
        if by_area.get(&area).is_some_and(|ex| nc < ex.summary.node_count) {
            changed = true;
            continue;
        }
        let next = make_profile(&area, conf, nc, p.summary.catalog, p.summary.sub_catalog);
        changed |= next.summary != p.summary || was_mod || by_area.contains_key(&area);
        by_area.insert(area, next);
    }

    if geo_dirty && !geo_pool.is_empty() {
        write_json_atomic(&cloud_geo_file(), &geo_pool, false, None);
    }

    if let Some(base) = by_area.get("hk").or_else(|| by_area.get("jp")).or_else(|| by_area.values().next()).cloned() {
        let def_sign = base.conf["user"]["speed_sign"].as_str().unwrap_or(FALLBACK_SIGN).to_string();
        let areas: BTreeSet<String> = by_area.keys().chain(geo_pool.keys()).filter(|k| !is_internal_geo_key(k)).cloned().collect();
        for area in areas {
            let area_nodes = nodes_by_area.entry(area.clone()).or_default();
            if let Some(uris) = geo_pool.get(&area).filter(|u| !u.is_empty()) {
                area_nodes.retain(|u, _| uris.contains(u));
                for u in uris {
                    area_nodes.entry(u.clone()).or_insert_with(|| json!({"node": u, "ping": 25, "speed_sign": def_sign}));
                }
            }
            if area_nodes.is_empty() {
                continue;
            }
            let uris: Vec<String> = area_nodes.keys().cloned().collect();
            let want_geo = minimal_region_geo(&area, &uris);
            let want_nodes = Value::Array(area_nodes.values().cloned().collect());
            if let Some(ex) = by_area.get_mut(&area) {
                if ex.conf["server"]["allNode"] != want_nodes || ex.conf["server"]["geo"] != want_geo {
                    ex.conf["server"]["allNode"] = want_nodes;
                    ex.conf["server"]["tcp"] = json!([uris[0]]);
                    ex.conf["server"]["geo"] = want_geo;
                    ex.summary.node_count = uris.len();
                    changed = true;
                }
            } else {
                let mut syn = base.conf.clone();
                syn["game"]["area"] = json!(area);
                syn["game"]["dyn_line"] = Value::Bool(false);
                syn["server"]["tcp"] = json!([uris[0]]);
                syn["server"]["allNode"] = want_nodes;
                syn["server"]["geo"] = want_geo;
                let (clean, _) = sanitize_acc_conf(&syn, &dns_list);
                by_area.insert(area.clone(), make_profile(&area, clean, uris.len(), base.summary.catalog, base.summary.sub_catalog));
                changed = true;
            }
        }
    }

    let mut ordered: Vec<StoredProfile> = by_area.into_values().collect();
    ordered.sort_by_key(|p| profile_sort_key(&p.summary));
    let order_changed = ordered.iter().map(|p| p.summary.area.as_str()).ne(prev_order.iter().map(String::as_str));
    (ordered, geo_dirty || changed || order_changed)
}

pub fn fetch_cloud_seed(rounds: usize) -> Option<(StoredProfile, GeoPool)> {
    let mut merged = GeoPool::new();
    let (mut s5, mut ss) = ("USER831173:PASS331250181986".to_string(), "aes-256-cfb:PASS331250181986".to_string());
    let mut proxy_url = "https://dfs01.nn.com/v2/default/1794272400/3393/pcipwhite.txt".to_string();
    let headers = [
        ("Content-Type", "application/json"), ("appId", APP_ID), ("version", "600"),
        ("reqChannel", "2"), ("platform", "2"), ("busiType", BUSI_TYPE),
    ];

    thread::scope(|s| {
        let white_h = s.spawn(|| curl_json("GET", "https://opapi.xxghh.biz/speed/gamemaster/white/pc", &headers[1..], None, 4).ok());
        let area_hs: Vec<_> = (0..rounds)
            .map(|_| s.spawn(|| curl_json("POST", "https://opapi.xxghh.biz/speed/gamemaster/nodeInfo/areaRule?handleMobileRule=1", &headers, Some("{}"), 4).ok()))
            .collect();
        if let Ok(Some(wv)) = white_h.join() {
            if let Some(u) = wv["retData"]["fileUrl"].as_str().filter(|u| !u.is_empty()) {
                proxy_url = u.to_string();
            }
        }
        for h in area_hs {
            let Ok(Some(resp)) = h.join() else { continue };
            for (gk, gv) in resp["retData"].as_object().into_iter().flatten() {
                let low = gk.trim().to_lowercase();
                if is_internal_geo_key(&low) {
                    continue;
                }
                for n in gv["nodes"].as_array().into_iter().flatten() {
                    let ip = n["proxyIp"].as_str().unwrap_or("").trim();
                    if ip.is_empty() {
                        continue;
                    }
                    let port = n["proxyPort"].as_i64().unwrap_or(5438);
                    let user = n["proxyUser"].as_str().unwrap_or("USER831173").trim();
                    let pass = n["proxyPass"].as_str().unwrap_or("PASS331250181986").trim();
                    let enc = n["encryptedMethod"].as_str().unwrap_or("aes-256-cfb").trim();
                    s5 = format!("{user}:{pass}");
                    ss = format!("{enc}:{pass}");
                    merged.entry(low.clone()).or_default().insert(format!("s5://{user}:{pass}@{ip}:{port}"));
                }
            }
        }
    });
    if merged.is_empty() {
        return None;
    }

    let cfg = load_account_config();
    let ini = read_ini_values();
    let hk_uris: Vec<String> = merged.get("hk").map(|s| s.iter().cloned().collect()).unwrap_or_default();
    let hk_nodes: Vec<Value> = hk_uris.iter().map(|u| json!({"node": u, "ping": 25, "speed_sign": FALLBACK_SIGN})).collect();
    let off = json!({"enable": false, "interval": 0, "url": ""});
    let seed = json!({
        "game": {"area": "hk", "dyn_line": false, "dynamic_geo_threshold": "1,50", "dynamic_geo_udp": false, "id": "2c92a50b86b5ad730186b5b58f980003", "proxy": proxy_url},
        "ipdata": {"path": "/opt/leigod/config/ipdatacloud_country.xdb"},
        "limit": {"cdn_kb": 0, "data_kb": 16384, "down_kb": 8192, "play_kb": 8192, "up_kb": 8192},
        "log": {"level": "none", "outFile": false},
        "report": {
            "domain": off, "engineEventsReport": off, "flowReport": off, "ipPortProtocolReport": off, "statistics": off,
            "heart": {"enable": true, "interval": 180, "url": "https://opapi.xxghh.biz/speed/router/heartbeat"},
        },
        "rules": [{"host": ["geo:cn"], "serv": ["direct"]}],
        "server": {
            "allNode": hk_nodes, "auth": {"s5": s5, "ss": ss}, "dns": resolve_local_dns_list(&cfg.custom_dns),
            "dynNode": [], "geo": minimal_region_geo("hk", &hk_uris), "tagNodeList": [],
            "tcp": [hk_uris.first().cloned().unwrap_or_default()],
        },
        "user": {
            "app_id": if cfg.app_id.trim().is_empty() { APP_ID } else { cfg.app_id.trim() },
            "id": if !cfg.user_id.trim().is_empty() { cfg.user_id.trim().to_string() } else { ini.user_id },
            "reqChannel": if cfg.req_channel.trim().is_empty() { "2" } else { cfg.req_channel.trim() },
            "speed_sign": FALLBACK_SIGN,
            "token": if is_valid_ptoken(&cfg.p_token) { cfg.p_token.trim().to_string() } else { ini.rtoken },
            "version": "600",
        }
    });
    Some((make_profile("hk", seed, hk_uris.len(), 2, 0), merged))
}

pub fn scan_profiles() -> (Vec<StoredProfile>, u64) {
    let sig = [file_sig(&profiles_file()), file_sig(&cloud_geo_file()), file_sig(&state_dir().join("account.json"))];
    if let Ok(g) = store().lock() {
        if g.last_sig == sig && !g.profiles.is_empty() {
            return (g.profiles.clone(), g.rev);
        }
    }
    let saved: Vec<StoredProfile> = read_json_or_default(&profiles_file());
    let (profiles, changed) = consolidate_regional_profiles(saved, None);
    if profiles.is_empty() {
        if let Some((seed, geo)) = fetch_cloud_seed(6) {
            let (cons, _) = consolidate_regional_profiles(vec![seed], Some(geo));
            save_profiles(&cons);
            return (cons, store().lock().map_or(1, |g| g.rev));
        }
    } else if changed {
        save_profiles(&profiles);
    }
    let mut rev = 1;
    if let Ok(mut g) = store().lock() {
        g.profiles = profiles.clone();
        g.last_sig = sig;
        rev = g.rev;
    }
    (profiles, rev)
}

pub fn refresh_cloud_profiles(rounds: usize) -> Result<usize, String> {
    let (seed, geo) = fetch_cloud_seed(rounds).ok_or("从雷神云端拉取节点失败，请检查网络连接")?;
    let mut profiles: Vec<StoredProfile> = read_json_or_default(&profiles_file());
    profiles.push(seed);
    let (cons, _) = consolidate_regional_profiles(profiles, Some(geo));
    save_profiles(&cons);
    Ok(cons.len())
}

#[derive(Clone, Debug)]
struct NodeProbeStats {
    min_rtt: f64,
    median_rtt: f64,
    jitter: f64,
    loss_count: usize,
}

impl NodeProbeStats {
    fn from_samples(mut s: Vec<f64>, total: usize) -> Option<Self> {
        if s.is_empty() {
            return None;
        }
        s.sort_by(f64::total_cmp);
        let mid = s.len() / 2;
        let median_rtt = if s.len() % 2 == 1 { s[mid] } else { (s[mid - 1] + s[mid]) * 0.5 };
        Some(Self { min_rtt: s[0], median_rtt, jitter: (s[s.len() - 1] - s[0]).max(0.0), loss_count: total.saturating_sub(s.len()) })
    }
    fn is_likely_tproxy(&self) -> bool {
        self.min_rtt < 4.0 || self.median_rtt < 5.0
    }
    fn score(&self) -> f64 {
        self.median_rtt + self.jitter * 0.5 + (self.loss_count as f64) * 150.0
    }
}

pub fn node_uri_endpoint(uri: &str) -> String {
    uri.rsplit('@').next().unwrap_or(uri).trim().to_string()
}

pub fn current_active_node_endpoint() -> String {
    node_selection()
        .lock()
        .ok()
        .filter(|g| !g.current.is_empty())
        .map(|g| node_uri_endpoint(&g.current))
        .unwrap_or_default()
}

pub fn clear_active_node_state() {
    if let Ok(mut g) = node_selection().lock() {
        g.current.clear();
        g.excluded.clear();
    }
}

pub fn mark_current_node_excluded(area: &str) {
    let low = area.trim().to_lowercase();
    if low.is_empty() {
        return;
    }
    if let Ok(mut g) = node_selection().lock() {
        let cur = g.current.clone();
        if !cur.is_empty() {
            let list = g.excluded.entry(low).or_default();
            if !list.contains(&cur) {
                list.push(cur);
            }
        }
    }
}

fn probe_node(uri: &str) -> Option<NodeProbeStats> {
    let hp = uri.rsplit('@').next()?.trim();
    let addr = hp.parse::<SocketAddr>().ok().or_else(|| hp.to_socket_addrs().ok()?.next())?;
    let mut samples = Vec::with_capacity(3);
    for r in 0..3 {
        let t0 = Instant::now();
        if TcpStream::connect_timeout(&addr, Duration::from_millis(if r == 0 { 220 } else { 180 })).is_ok() {
            samples.push(t0.elapsed().as_secs_f64() * 1000.0);
        } else if r == 0 {
            return None;
        }
        if r < 2 {
            thread::sleep(Duration::from_millis(10));
        }
    }
    NodeProbeStats::from_samples(samples, 3)
}

fn rank_nodes_from_stats(all_nodes: Vec<Value>, stats: &HashMap<String, NodeProbeStats>, excluded: &[String]) -> Option<Vec<Value>> {
    let live: Vec<Value> = all_nodes.into_iter().filter(|n| n["node"].as_str().is_some_and(|u| stats.contains_key(u))).collect();
    if live.is_empty() {
        return None;
    }
    let clean: Vec<Value> = live.iter().filter(|n| n["node"].as_str().and_then(|u| stats.get(u)).is_some_and(|s| !s.is_likely_tproxy())).cloned().collect();
    let mut ranked = if clean.is_empty() { live } else { clean };
    let all_ex = !excluded.is_empty() && ranked.iter().all(|n| n["node"].as_str().is_some_and(|u| excluded.iter().any(|e| e == u)));
    ranked.sort_by(|a, b| {
        let (ua, ub) = (a["node"].as_str().unwrap_or(""), b["node"].as_str().unwrap_or(""));
        let (ea, eb) = (!all_ex && excluded.iter().any(|e| e == ua), !all_ex && excluded.iter().any(|e| e == ub));
        ea.cmp(&eb).then_with(|| stats.get(ua).map_or(9999.0, NodeProbeStats::score).total_cmp(&stats.get(ub).map_or(9999.0, NodeProbeStats::score)))
    });
    for n in &mut ranked {
        if let Some(st) = n["node"].as_str().and_then(|u| stats.get(u)) {
            n["ping"] = json!((st.median_rtt.round() as i64).max(1));
        }
    }
    Some(ranked)
}

pub fn prepare_live_conf(mut conf: Value, p_token: &str, user_id: &str, app_id: &str, req_channel: &str) -> Value {
    let area = conf["game"]["area"].as_str().unwrap_or("").trim().to_lowercase();
    if let Some(u) = conf.get_mut("user").and_then(Value::as_object_mut) {
        for (k, v) in [("token", p_token), ("id", user_id), ("app_id", app_id), ("reqChannel", req_channel)] {
            if !v.trim().is_empty() {
                u.insert(k.to_string(), json!(v.trim()));
            }
        }
    }
    let Some(srv) = conf.get_mut("server").and_then(Value::as_object_mut) else { return conf };
    let all_nodes = srv.get("allNode").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut cands: BTreeSet<String> = all_nodes.iter().filter_map(|n| n["node"].as_str().map(str::to_string)).collect();
    for (gk, gv) in srv.get("geo").and_then(Value::as_object).into_iter().flatten() {
        if gk.eq_ignore_ascii_case(&area) {
            cands.extend(gv.as_array().into_iter().flatten().filter_map(Value::as_str).filter(|u| !u.is_empty() && *u != "direct").map(str::to_string));
        }
    }

    let excluded = node_selection().lock().ok().and_then(|g| g.excluded.get(&area).cloned()).unwrap_or_default();
    let mut chosen = srv.get("tcp").and_then(|v| v.as_array()?.first()?.as_str()).unwrap_or("").to_string();

    if !cands.is_empty() {
        let mut stats = HashMap::new();
        thread::scope(|s| {
            let hs: Vec<_> = cands.iter().map(|u| s.spawn(move || (u.as_str(), probe_node(u)))).collect();
            for h in hs {
                if let Ok((u, Some(st))) = h.join() {
                    stats.insert(u.to_string(), st);
                }
            }
        });
        if let Some(ranked) = rank_nodes_from_stats(all_nodes, &stats, &excluded) {
            if let Some(first) = ranked.first().and_then(|n| n["node"].as_str()) {
                chosen = first.to_string();
                srv.insert("tcp".to_string(), json!([first]));
            }
            let live_uris: Vec<String> = ranked.iter().filter_map(|n| n["node"].as_str().map(str::to_string)).collect();
            if !area.is_empty() && !live_uris.is_empty() {
                srv.insert("geo".to_string(), minimal_region_geo(&area, &live_uris));
            }
            if !excluded.is_empty() && excluded.contains(&chosen) {
                if let Ok(mut g) = node_selection().lock() {
                    g.excluded.remove(&area);
                }
            }
            srv.insert("allNode".to_string(), Value::Array(ranked));
        }
    }
    if !chosen.is_empty() {
        if let Ok(mut g) = node_selection().lock() {
            g.current = chosen;
        }
    }
    conf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tproxy_filter_and_quality_ranking() {
        let nodes = vec![
            json!({"node": "s5://u:p@162.128.87.215:5438", "ping": 25}),
            json!({"node": "s5://u:p@117.50.29.210:5438", "ping": 25}),
            json!({"node": "s5://u:p@117.50.29.143:5438", "ping": 25}),
        ];
        let mut stats = HashMap::new();
        stats.insert("s5://u:p@162.128.87.215:5438".into(), NodeProbeStats::from_samples(vec![3.0, 1.4, 1.4], 3).unwrap());
        stats.insert("s5://u:p@117.50.29.210:5438".into(), NodeProbeStats::from_samples(vec![28.0, 29.0], 3).unwrap());
        stats.insert("s5://u:p@117.50.29.143:5438".into(), NodeProbeStats::from_samples(vec![34.0, 35.0, 34.5], 3).unwrap());

        let ranked = rank_nodes_from_stats(nodes.clone(), &stats, &[]).expect("ranked");
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0]["node"].as_str(), Some("s5://u:p@117.50.29.143:5438"));
        assert_eq!(ranked[1]["node"].as_str(), Some("s5://u:p@117.50.29.210:5438"));
        let rotated = rank_nodes_from_stats(nodes, &stats, &["s5://u:p@117.50.29.143:5438".into()]).expect("rotated");
        assert_eq!(rotated[0]["node"].as_str(), Some("s5://u:p@117.50.29.210:5438"));
    }

    #[test]
    fn test_node_uri_endpoint_redacts_creds() {
        assert_eq!(node_uri_endpoint("s5://USER123:PASS456@113.31.99.166:5438"), "113.31.99.166:5438");
    }
}
