use crate::net::{
    find_plugin_pid, read_ini_values, read_json_or_default, resolve_local_dns_list, state_dir,
    write_json_atomic,
};
use crate::rpc::{curl_json, is_valid_ptoken, load_account_config};
use crate::types::{
    canonical_geo_keys, format_region_continent, format_region_title, is_internal_geo_key,
    profile_sort_key, ProfileSummary, StoredProfile, APP_ID, BUSI_TYPE, FALLBACK_SIGN, LEIGOD_DIR,
};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

type GeoPool = BTreeMap<String, BTreeSet<String>>;
type AreaNodeMap = BTreeMap<String, BTreeMap<String, Value>>;

struct ProfileCache {
    last_sig: Vec<(u64, u64)>,
    profiles: Vec<StoredProfile>,
    rev: u64,
    p_token: String,
}

fn store() -> &'static Mutex<ProfileCache> {
    static STORE: OnceLock<Mutex<ProfileCache>> = OnceLock::new();
    STORE.get_or_init(|| {
        Mutex::new(ProfileCache {
            last_sig: Vec::new(),
            profiles: Vec::new(),
            rev: 1,
            p_token: String::new(),
        })
    })
}

fn profiles_file() -> PathBuf {
    state_dir().join("saved_profiles.json")
}

fn cloud_geo_file() -> PathBuf {
    state_dir().join("cloud_geo.json")
}

fn file_sig(p: &Path) -> (u64, u64) {
    fs::metadata(p).map(|m| (m.mtime_nsec() as u64, m.len())).unwrap_or((0, 0))
}

pub fn invalidate_profile_cache() {
    if let Ok(mut g) = store().lock() {
        g.last_sig.clear();
    }
}

pub fn cached_profile_p_token() -> String {
    if let Ok(g) = store().lock() {
        if !g.p_token.is_empty() {
            return g.p_token.clone();
        }
    }
    load_saved_profiles()
        .into_iter()
        .find_map(|p| {
            let tok = p.conf["user"]["token"].as_str()?.trim();
            is_valid_ptoken(tok).then(|| tok.to_string())
        })
        .inspect(|tok| {
            if let Ok(mut g) = store().lock() {
                g.p_token = tok.clone();
            }
        })
        .unwrap_or_default()
}

pub fn load_saved_profiles() -> Vec<StoredProfile> {
    read_json_or_default(&profiles_file())
}

fn load_cloud_geo() -> GeoPool {
    read_json_or_default(&cloud_geo_file())
}

fn save_cloud_geo(geo: &GeoPool) {
    if !geo.is_empty() {
        write_json_atomic(&cloud_geo_file(), geo, false, None);
    }
}

pub fn save_profiles(profiles: &[StoredProfile]) {
    write_json_atomic(&profiles_file(), &profiles, true, None);

    let found_ptok = profiles
        .iter()
        .filter_map(|p| p.conf["user"]["token"].as_str())
        .map(str::trim)
        .find(|t| is_valid_ptoken(t))
        .map(str::to_string);

    if let Ok(mut g) = store().lock() {
        g.profiles = profiles.to_vec();
        g.rev = g.rev.wrapping_add(1).max(1);
        g.last_sig.clear();
        if let Some(tok) = found_ptok {
            g.p_token = tok;
        }
    }
}

fn make_stored_profile(
    area: &str,
    conf: Value,
    node_count: usize,
    catalog: i64,
    sub_catalog: i64,
) -> StoredProfile {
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

fn disable_telemetry_reports(parsed: &mut Value) -> bool {
    let Some(report) = parsed.get_mut("report").and_then(Value::as_object_mut) else {
        return false;
    };
    let mut modified = false;
    for (k, v) in report.iter_mut().filter(|(k, _)| k.as_str() != "heart") {
        let Some(obj) = v.as_object_mut() else { continue };
        if obj.get("enable") != Some(&Value::Bool(false))
            || !obj.get("url").and_then(Value::as_str).unwrap_or("").is_empty()
        {
            obj.insert("enable".to_string(), Value::Bool(false));
            obj.insert("interval".to_string(), json!(0));
            obj.insert("url".to_string(), json!(""));
            let _ = k;
            modified = true;
        }
    }
    modified
}

pub fn sanitize_acc_conf(conf_input: &Value, dns_list: &[String]) -> (Value, bool) {
    let mut parsed: Value = match conf_input {
        Value::String(s) => serde_json::from_str(s).unwrap_or_else(|_| json!({})),
        other => other.clone(),
    };
    let mut modified = disable_telemetry_reports(&mut parsed);

    if let Some(log_cfg) = parsed.get_mut("log").and_then(Value::as_object_mut) {
        if log_cfg.get("level").and_then(Value::as_str) != Some("none")
            || log_cfg.get("outFile") != Some(&Value::Bool(false))
        {
            log_cfg.insert("level".to_string(), json!("none"));
            log_cfg.insert("outFile".to_string(), Value::Bool(false));
            modified = true;
        }
    }
    if let Some(limit_cfg) = parsed.get_mut("limit").and_then(Value::as_object_mut) {
        for (k, min_kb) in [("play_kb", 8192), ("down_kb", 8192), ("up_kb", 8192), ("data_kb", 16384)] {
            if limit_cfg.get(k).and_then(Value::as_i64).unwrap_or(0) < min_kb {
                limit_cfg.insert(k.to_string(), json!(min_kb));
                modified = true;
            }
        }
    }
    if let Some(ipdata_cfg) = parsed.get_mut("ipdata").and_then(Value::as_object_mut) {
        let xdb_path = "/opt/leigod/config/ipdatacloud_country.xdb";
        if ipdata_cfg.get("path").and_then(Value::as_str) != Some(xdb_path) {
            ipdata_cfg.insert("path".to_string(), json!(xdb_path));
            modified = true;
        }
    }
    if let Some(srv_cfg) = parsed.get_mut("server").and_then(Value::as_object_mut) {
        let want_dns = json!(dns_list);
        if srv_cfg.get("dns") != Some(&want_dns) {
            srv_cfg.insert("dns".to_string(), want_dns);
            modified = true;
        }
    }
    if let Some(game_cfg) = parsed.get_mut("game").and_then(Value::as_object_mut) {
        if game_cfg.get("dyn_line") != Some(&Value::Bool(false)) {
            game_cfg.insert("dyn_line".to_string(), Value::Bool(false));
            modified = true;
        }
    }
    let target_rules = json!([{"host": ["geo:cn"], "serv": ["direct"]}]);
    if parsed.get("rules") != Some(&target_rules) {
        if let Some(obj) = parsed.as_object_mut() {
            obj.insert("rules".to_string(), target_rules);
            modified = true;
        }
    }
    (parsed, modified)
}

fn minimal_region_geo(area: &str, uris: &[String]) -> Value {
    let mut m = Map::new();
    m.insert("cn".to_string(), json!(["direct"]));
    let arr: Vec<Value> = uris.iter().map(|u| json!(u)).collect();
    for key in canonical_geo_keys(area) {
        m.insert(key, Value::Array(arr.clone()));
    }
    Value::Object(m)
}

fn merge_geo_entries(pool: &mut GeoPool, extra: GeoPool) -> bool {
    let mut dirty = false;
    for (k, uris) in extra {
        let low = k.trim().to_lowercase();
        if is_internal_geo_key(&low) {
            continue;
        }
        let set = pool.entry(low).or_default();
        for u in uris {
            dirty |= set.insert(u);
        }
    }
    dirty
}

fn harvest_geo_from_conf(conf: &Value, pool: &mut GeoPool) -> bool {
    let Some(srv_geo) = conf["server"]["geo"].as_object() else { return false };
    let mut added = false;
    for (gk, gv) in srv_geo {
        let low = gk.trim().to_lowercase();
        if is_internal_geo_key(&low) {
            continue;
        }
        let Some(arr) = gv.as_array() else { continue };
        let set = pool.entry(low).or_default();
        for u in arr.iter().filter_map(Value::as_str).filter(|u| !u.is_empty() && *u != "direct") {
            added |= set.insert(u.to_string());
        }
    }
    added
}

fn collect_area_profiles(
    profiles: Vec<StoredProfile>,
    dns_list: &[String],
    geo_pool: &mut GeoPool,
    geo_dirty: &mut bool,
) -> (BTreeMap<String, StoredProfile>, AreaNodeMap, bool) {
    let mut by_area: BTreeMap<String, StoredProfile> = BTreeMap::new();
    let mut nodes_by_area: AreaNodeMap = BTreeMap::new();
    let mut changed = false;

    for p in profiles {
        let area = p.summary.area.trim().to_lowercase();
        if is_internal_geo_key(&area) {
            changed = true;
            continue;
        }
        let (conf_obj, was_mod) = sanitize_acc_conf(&p.conf, dns_list);
        *geo_dirty |= harvest_geo_from_conf(&conf_obj, geo_pool);

        let area_nodes = nodes_by_area.entry(area.clone()).or_default();
        if let Some(all_nodes) = conf_obj["server"]["allNode"].as_array() {
            for n in all_nodes {
                let Some(uri) = n["node"].as_str() else { continue };
                let sign = n["speed_sign"].as_str().unwrap_or(FALLBACK_SIGN);
                let replace = area_nodes
                    .get(uri)
                    .is_none_or(|old| old["speed_sign"].as_str() == Some(FALLBACK_SIGN) && sign != FALLBACK_SIGN);
                if replace {
                    area_nodes.insert(
                        uri.to_string(),
                        json!({"node": uri, "ping": n["ping"].as_i64().unwrap_or(20), "speed_sign": sign}),
                    );
                }
            }
        }

        let nc = conf_obj["server"]["allNode"].as_array().map_or(0, Vec::len);
        if by_area.get(&area).is_some_and(|ex| nc < ex.summary.node_count) {
            changed = true;
            continue;
        }
        let next = make_stored_profile(&area, conf_obj, nc, p.summary.catalog, p.summary.sub_catalog);
        if next.summary != p.summary || was_mod || by_area.contains_key(&area) {
            changed = true;
        }
        by_area.insert(area, next);
    }

    (by_area, nodes_by_area, changed)
}

fn sync_and_synthesize_regions(
    by_area: &mut BTreeMap<String, StoredProfile>,
    nodes_by_area: &mut AreaNodeMap,
    geo_pool: &GeoPool,
    dns_list: &[String],
) -> bool {
    let Some(base) = by_area
        .get("hk")
        .or_else(|| by_area.get("jp"))
        .or_else(|| by_area.values().next())
        .cloned()
    else {
        return false;
    };

    let default_sign = base.conf["user"]["speed_sign"]
        .as_str()
        .unwrap_or(FALLBACK_SIGN)
        .to_string();
    let all_areas: BTreeSet<String> = by_area
        .keys()
        .chain(geo_pool.keys())
        .filter(|k| !is_internal_geo_key(k))
        .cloned()
        .collect();

    let mut changed = false;
    for area in all_areas {
        let area_nodes = nodes_by_area.entry(area.clone()).or_default();
        if let Some(uris) = geo_pool.get(&area).filter(|u| !u.is_empty()) {
            area_nodes.retain(|u, _| uris.contains(u));
            for u in uris {
                area_nodes
                    .entry(u.clone())
                    .or_insert_with(|| json!({"node": u, "ping": 25, "speed_sign": default_sign}));
            }
        }
        if area_nodes.is_empty() {
            continue;
        }

        let node_list: Vec<Value> = area_nodes.values().cloned().collect();
        let uri_strings: Vec<String> = area_nodes.keys().cloned().collect();
        let first_uri = uri_strings[0].clone();
        let want_geo = minimal_region_geo(&area, &uri_strings);
        let want_nodes = Value::Array(node_list.clone());

        if let Some(existing) = by_area.get_mut(&area) {
            if existing.conf["server"]["allNode"] != want_nodes || existing.conf["server"]["geo"] != want_geo {
                existing.conf["server"]["allNode"] = want_nodes;
                existing.conf["server"]["tcp"] = json!([first_uri]);
                existing.conf["server"]["geo"] = want_geo;
                existing.summary.node_count = node_list.len();
                changed = true;
            }
        } else {
            let mut syn_conf = base.conf.clone();
            syn_conf["game"]["area"] = json!(area);
            syn_conf["game"]["dyn_line"] = Value::Bool(false);
            syn_conf["server"]["tcp"] = json!([first_uri]);
            syn_conf["server"]["allNode"] = want_nodes;
            syn_conf["server"]["geo"] = want_geo;
            let (clean_conf, _) = sanitize_acc_conf(&syn_conf, dns_list);
            by_area.insert(
                area.clone(),
                make_stored_profile(
                    &area,
                    clean_conf,
                    node_list.len(),
                    base.summary.catalog,
                    base.summary.sub_catalog,
                ),
            );
            changed = true;
        }
    }
    changed
}

pub fn consolidate_regional_profiles(
    profiles: Vec<StoredProfile>,
    extra_geo: Option<GeoPool>,
) -> (Vec<StoredProfile>, bool) {
    let dns_list = resolve_local_dns_list(&load_account_config().custom_dns);
    let prev_order: Vec<String> = profiles.iter().map(|p| p.summary.area.clone()).collect();

    let mut geo_pool = load_cloud_geo();
    let mut geo_dirty = extra_geo.is_some_and(|extra| merge_geo_entries(&mut geo_pool, extra));

    let (mut by_area, mut nodes_by_area, collected_changed) =
        collect_area_profiles(profiles, &dns_list, &mut geo_pool, &mut geo_dirty);

    if geo_dirty {
        save_cloud_geo(&geo_pool);
    }

    let synth_changed = sync_and_synthesize_regions(&mut by_area, &mut nodes_by_area, &geo_pool, &dns_list);
    let mut ordered: Vec<StoredProfile> = by_area.into_values().collect();
    ordered.sort_by_key(|p| profile_sort_key(&p.summary));

    let order_changed = ordered
        .iter()
        .map(|p| p.summary.area.as_str())
        .ne(prev_order.iter().map(String::as_str));

    (ordered, geo_dirty || collected_changed || synth_changed || order_changed)
}

pub fn fetch_cloud_seed(rounds: usize) -> Option<(StoredProfile, GeoPool)> {
    let mut merged_geo = GeoPool::new();
    let mut s5_auth = "USER831173:PASS331250181986".to_string();
    let mut ss_auth = "aes-256-cfb:PASS331250181986".to_string();
    let mut proxy_url = "https://dfs01.nn.com/v2/default/1794272400/3393/pcipwhite.txt".to_string();

    let common_headers = [
        ("Content-Type", "application/json"),
        ("appId", APP_ID),
        ("version", "600"),
        ("reqChannel", "2"),
        ("platform", "2"),
        ("busiType", BUSI_TYPE),
    ];

    thread::scope(|s| {
        let white_h = s.spawn(|| {
            curl_json("GET", "https://opapi.xxghh.biz/speed/gamemaster/white/pc", &common_headers[1..], None, 4).ok()
        });
        let area_hs: Vec<_> = (0..rounds)
            .map(|_| {
                s.spawn(|| {
                    curl_json(
                        "POST",
                        "https://opapi.xxghh.biz/speed/gamemaster/nodeInfo/areaRule?handleMobileRule=1",
                        &common_headers,
                        Some("{}"),
                        4,
                    )
                    .ok()
                })
            })
            .collect();

        if let Ok(Some(wv)) = white_h.join() {
            if let Some(u) = wv["retData"]["fileUrl"].as_str().filter(|u| !u.is_empty()) {
                proxy_url = u.to_string();
            }
        }
        for h in area_hs {
            let Ok(Some(resp)) = h.join() else { continue };
            let Some(ret_data) = resp["retData"].as_object() else { continue };
            for (gk, gv) in ret_data {
                let low = gk.trim().to_lowercase();
                if is_internal_geo_key(&low) {
                    continue;
                }
                let Some(nodes) = gv["nodes"].as_array() else { continue };
                for n in nodes {
                    let ip = n["proxyIp"].as_str().unwrap_or("").trim();
                    if ip.is_empty() {
                        continue;
                    }
                    let port = n["proxyPort"].as_i64().unwrap_or(5438);
                    let user = n["proxyUser"].as_str().unwrap_or("USER831173").trim();
                    let pass = n["proxyPass"].as_str().unwrap_or("PASS331250181986").trim();
                    let enc = n["encryptedMethod"].as_str().unwrap_or("aes-256-cfb").trim();
                    s5_auth = format!("{user}:{pass}");
                    ss_auth = format!("{enc}:{pass}");
                    merged_geo.entry(low.clone()).or_default().insert(format!("s5://{user}:{pass}@{ip}:{port}"));
                }
            }
        }
    });

    if merged_geo.is_empty() {
        return None;
    }

    let acct_cfg = load_account_config();
    let dns_list = resolve_local_dns_list(&acct_cfg.custom_dns);
    let ini = read_ini_values();
    let uid = if !acct_cfg.user_id.trim().is_empty() {
        acct_cfg.user_id.trim().to_string()
    } else {
        ini.user_id
    };
    let utok = if is_valid_ptoken(&acct_cfg.p_token) {
        acct_cfg.p_token.trim().to_string()
    } else {
        ini.rtoken
    };

    let hk_uris: Vec<String> = merged_geo.get("hk").map(|s| s.iter().cloned().collect()).unwrap_or_default();
    let hk_nodes: Vec<Value> = hk_uris
        .iter()
        .map(|u| json!({"node": u, "ping": 25, "speed_sign": FALLBACK_SIGN}))
        .collect();
    let first_tcp = hk_uris.first().cloned().unwrap_or_default();

    let user_app_id = if !acct_cfg.app_id.trim().is_empty() {
        acct_cfg.app_id.trim()
    } else {
        APP_ID
    };
    let user_req_channel = if !acct_cfg.req_channel.trim().is_empty() {
        acct_cfg.req_channel.trim()
    } else {
        "2"
    };

    let seed_conf = json!({
        "game": {
            "area": "hk",
            "dyn_line": false,
            "dynamic_geo_threshold": "1,50",
            "dynamic_geo_udp": false,
            "id": "2c92a50b86b5ad730186b5b58f980003",
            "proxy": proxy_url,
        },
        "ipdata": {"path": "/opt/leigod/config/ipdatacloud_country.xdb"},
        "limit": {"cdn_kb": 0, "data_kb": 16384, "down_kb": 8192, "play_kb": 8192, "up_kb": 8192},
        "log": {"level": "none", "outFile": false},
        "report": {
            "domain": {"enable": false, "interval": 0, "url": ""},
            "engineEventsReport": {"enable": false, "interval": 0, "url": ""},
            "flowReport": {"enable": false, "interval": 0, "url": ""},
            "heart": {"enable": true, "interval": 180, "url": "https://opapi.xxghh.biz/speed/router/heartbeat"},
            "ipPortProtocolReport": {"enable": false, "interval": 0, "url": ""},
            "statistics": {"enable": false, "interval": 0, "url": ""},
        },
        "rules": [{"host": ["geo:cn"], "serv": ["direct"]}],
        "server": {
            "allNode": hk_nodes,
            "auth": {"s5": s5_auth, "ss": ss_auth},
            "dns": dns_list,
            "dynNode": [],
            "geo": minimal_region_geo("hk", &hk_uris),
            "tagNodeList": [],
            "tcp": [first_tcp],
        },
        "user": {
            "app_id": user_app_id,
            "id": uid,
            "reqChannel": user_req_channel,
            "speed_sign": FALLBACK_SIGN,
            "token": utok,
            "version": "600",
        }
    });

    Some((make_stored_profile("hk", seed_conf, hk_uris.len(), 2, 0), merged_geo))
}

fn capture_from_core_conf(
    core_file: &Path,
    dns_list: &[String],
    profiles: &mut Vec<StoredProfile>,
) -> bool {
    let Ok(text) = fs::read_to_string(core_file) else { return false };
    let Ok(mut core_meta) = serde_json::from_str::<Value>(&text) else { return false };
    let Some(acc_list) = core_meta.get_mut("acceleration").and_then(Value::as_array_mut) else {
        return false;
    };

    let mut core_mod = false;
    let mut changed = false;

    for item in acc_list {
        let Some(obj) = item.as_object_mut() else { continue };
        for dev_val in obj.values_mut() {
            if dev_val.get("acc_conf").is_none() {
                continue;
            }
            let (parsed, was_mod) = sanitize_acc_conf(&dev_val["acc_conf"], dns_list);
            if was_mod {
                if let Ok(raw_text) = serde_json::to_string(&parsed) {
                    dev_val["acc_conf"] = json!(raw_text);
                    core_mod = true;
                }
            }
            let area = parsed["game"]["area"]
                .as_str()
                .or_else(|| dev_val["game_area"].as_str())
                .unwrap_or("")
                .trim()
                .to_lowercase();
            if is_internal_geo_key(&area) {
                continue;
            }
            let nc = parsed["server"]["allNode"].as_array().map_or(0, Vec::len);
            let catalog = dev_val["device_type"]
                .as_i64()
                .or_else(|| dev_val["catalog_type"].as_i64())
                .unwrap_or(2);
            let sub_cat = dev_val["sub_type"].as_i64().unwrap_or(0);
            let entry = make_stored_profile(&area, parsed, nc, catalog, sub_cat);

            if let Some(old) = profiles.iter_mut().find(|p| p.summary.id == entry.summary.id) {
                if old.conf != entry.conf {
                    *old = entry;
                    changed = true;
                }
            } else {
                profiles.insert(0, entry);
                changed = true;
            }
        }
    }

    if core_mod {
        if let Ok(s) = serde_json::to_string(&core_meta) {
            let _ = fs::write(core_file, s);
        }
    }
    changed
}

pub fn scan_profiles() -> (Vec<StoredProfile>, u64) {
    let mut candidate_dirs = vec![PathBuf::from(LEIGOD_DIR).join("config"), PathBuf::from("/tmp/acc")];
    if let Some(pid) = find_plugin_pid() {
        candidate_dirs.push(PathBuf::from(format!("/proc/{pid}/root/tmp/acc")));
        candidate_dirs.push(PathBuf::from(format!("/proc/{pid}/root/opt/leigod/config")));
    }

    let mut sig = vec![
        file_sig(&profiles_file()),
        file_sig(&cloud_geo_file()),
        file_sig(&state_dir().join("account.json")),
    ];
    sig.extend(candidate_dirs.iter().map(|d| file_sig(&d.join("acc_core_conf.json"))));

    if let Ok(guard) = store().lock() {
        if guard.last_sig == sig && !guard.profiles.is_empty() {
            return (guard.profiles.clone(), guard.rev);
        }
    }

    let dns_list = resolve_local_dns_list(&load_account_config().custom_dns);
    let (mut profiles, mut changed) = consolidate_regional_profiles(load_saved_profiles(), None);

    if let Some(core_file) = candidate_dirs
        .iter()
        .map(|d| d.join("acc_core_conf.json"))
        .find(|f| f.is_file())
    {
        changed |= capture_from_core_conf(&core_file, &dns_list, &mut profiles);
    }

    if profiles.is_empty() {
        if let Some((seed, geo)) = fetch_cloud_seed(6) {
            profiles.push(seed);
            let (cons, _) = consolidate_regional_profiles(profiles, Some(geo));
            save_profiles(&cons);
            let rev = store().lock().map(|g| g.rev).unwrap_or(1);
            return (cons, rev);
        }
    }

    if changed {
        let (cons, _) = consolidate_regional_profiles(profiles, None);
        profiles = cons;
        save_profiles(&profiles);
    }

    let mut rev = 1;
    if let Ok(mut guard) = store().lock() {
        guard.profiles = profiles.clone();
        guard.last_sig = sig;
        rev = guard.rev;
    }
    (profiles, rev)
}

pub fn refresh_cloud_profiles(rounds: usize) -> Result<usize, String> {
    let (seed, geo) = fetch_cloud_seed(rounds).ok_or("从雷神云端拉取节点失败，请检查网络连接")?;
    let mut profiles = load_saved_profiles();
    profiles.push(seed);
    let (cons, _) = consolidate_regional_profiles(profiles, Some(geo));
    let count = cons.len();
    save_profiles(&cons);
    Ok(count)
}

const PROBE_ROUNDS: usize = 3;
const PROBE_FIRST_TIMEOUT_MS: u64 = 220;
const PROBE_NEXT_TIMEOUT_MS: u64 = 180;
const PROBE_GAP_MS: u64 = 10;
const TPROXY_MIN_RTT_MS: f64 = 4.0;
const TPROXY_MEDIAN_RTT_MS: f64 = 5.0;
const LOSS_PENALTY_MS: f64 = 150.0;

#[derive(Clone, Debug)]
struct NodeProbeStats {
    min_rtt: f64,
    median_rtt: f64,
    jitter: f64,
    loss_count: usize,
}

impl NodeProbeStats {
    fn from_samples(mut samples: Vec<f64>, total_rounds: usize) -> Option<Self> {
        if samples.is_empty() {
            return None;
        }
        samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let min_rtt = samples[0];
        let max_rtt = samples[samples.len() - 1];
        let median_rtt = if samples.len() % 2 == 1 {
            samples[samples.len() / 2]
        } else {
            let mid = samples.len() / 2;
            (samples[mid - 1] + samples[mid]) * 0.5
        };
        let loss_count = total_rounds.saturating_sub(samples.len());
        Some(Self {
            min_rtt,
            median_rtt,
            jitter: (max_rtt - min_rtt).max(0.0),
            loss_count,
        })
    }

    fn is_likely_tproxy(&self) -> bool {
        self.min_rtt < TPROXY_MIN_RTT_MS || self.median_rtt < TPROXY_MEDIAN_RTT_MS
    }

    fn score(&self) -> f64 {
        self.median_rtt + self.jitter * 0.5 + (self.loss_count as f64) * LOSS_PENALTY_MS
    }
}

struct NodeSelectionState {
    current_uri: String,
    excluded_by_area: HashMap<String, Vec<String>>,
}

fn node_selection() -> &'static Mutex<NodeSelectionState> {
    static SEL: OnceLock<Mutex<NodeSelectionState>> = OnceLock::new();
    SEL.get_or_init(|| {
        Mutex::new(NodeSelectionState {
            current_uri: String::new(),
            excluded_by_area: HashMap::new(),
        })
    })
}

pub fn node_uri_endpoint(uri: &str) -> String {
    uri.rsplit('@').next().unwrap_or(uri).trim().to_string()
}

pub fn current_active_node_endpoint() -> String {
    node_selection()
        .lock()
        .ok()
        .map(|g| {
            if g.current_uri.is_empty() {
                String::new()
            } else {
                node_uri_endpoint(&g.current_uri)
            }
        })
        .unwrap_or_default()
}

pub fn clear_active_node_state() {
    if let Ok(mut g) = node_selection().lock() {
        g.current_uri.clear();
        g.excluded_by_area.clear();
    }
}

pub fn mark_current_node_excluded(area: &str) {
    let area_low = area.trim().to_lowercase();
    if area_low.is_empty() {
        return;
    }
    if let Ok(mut g) = node_selection().lock() {
        let cur = g.current_uri.clone();
        if !cur.is_empty() {
            let list = g.excluded_by_area.entry(area_low).or_default();
            if !list.iter().any(|u| u == &cur) {
                list.push(cur);
            }
        }
    }
}

fn probe_node_uri_stats(
    uri: &str,
    rounds: usize,
    first_timeout: Duration,
    next_timeout: Duration,
) -> Option<NodeProbeStats> {
    let hp = uri.rsplit('@').next()?.trim();
    let addr = hp
        .parse::<std::net::SocketAddr>()
        .ok()
        .or_else(|| hp.to_socket_addrs().ok()?.next())?;
    let mut samples = Vec::with_capacity(rounds);
    for r in 0..rounds {
        let timeout = if r == 0 { first_timeout } else { next_timeout };
        let t0 = Instant::now();
        if TcpStream::connect_timeout(&addr, timeout).is_ok() {
            samples.push(t0.elapsed().as_secs_f64() * 1000.0);
        } else if r == 0 {
            // Fail fast on unreachable/blackholed nodes so one dead node doesn't stall startup
            return None;
        }
        if r + 1 < rounds {
            thread::sleep(Duration::from_millis(PROBE_GAP_MS));
        }
    }
    NodeProbeStats::from_samples(samples, rounds)
}

fn rank_nodes_from_stats(
    all_nodes: Vec<Value>,
    stats_map: &HashMap<String, NodeProbeStats>,
    excluded: &[String],
) -> Option<Vec<Value>> {
    let live_nodes: Vec<Value> = all_nodes
        .into_iter()
        .filter(|n| n["node"].as_str().is_some_and(|u| stats_map.contains_key(u)))
        .collect();
    if live_nodes.is_empty() {
        return None;
    }

    let non_tproxy: Vec<Value> = live_nodes
        .iter()
        .filter(|n| {
            n["node"]
                .as_str()
                .and_then(|u| stats_map.get(u))
                .is_some_and(|s| !s.is_likely_tproxy())
        })
        .cloned()
        .collect();
    let mut ranked = if non_tproxy.is_empty() { live_nodes } else { non_tproxy };

    let all_excluded = !excluded.is_empty()
        && ranked
            .iter()
            .all(|n| n["node"].as_str().is_some_and(|u| excluded.iter().any(|e| e == u)));

    ranked.sort_by(|a, b| {
        let ua = a["node"].as_str().unwrap_or("");
        let ub = b["node"].as_str().unwrap_or("");
        let ex_a = !all_excluded && excluded.iter().any(|e| e == ua);
        let ex_b = !all_excluded && excluded.iter().any(|e| e == ub);
        let sa = stats_map.get(ua).map_or(9999.0, NodeProbeStats::score);
        let sb = stats_map.get(ub).map_or(9999.0, NodeProbeStats::score);
        ex_a.cmp(&ex_b)
            .then_with(|| sa.partial_cmp(&sb).unwrap_or(std::cmp::Ordering::Equal))
    });

    for n in &mut ranked {
        if let Some(st) = n["node"].as_str().and_then(|u| stats_map.get(u)) {
            n["ping"] = json!((st.median_rtt.round() as i64).max(1));
        }
    }
    Some(ranked)
}

fn probe_and_rank_nodes(
    all_nodes: Vec<Value>,
    candidate_uris: &BTreeSet<String>,
    excluded: &[String],
) -> Option<Vec<Value>> {
    let first_timeout = Duration::from_millis(PROBE_FIRST_TIMEOUT_MS);
    let next_timeout = Duration::from_millis(PROBE_NEXT_TIMEOUT_MS);
    let uris_vec: Vec<&str> = candidate_uris.iter().map(String::as_str).collect();
    let mut stats_map = HashMap::new();

    thread::scope(|s| {
        let handles: Vec<_> = uris_vec
            .into_iter()
            .map(|u| {
                s.spawn(move || (u, probe_node_uri_stats(u, PROBE_ROUNDS, first_timeout, next_timeout)))
            })
            .collect();
        for h in handles {
            if let Ok((u, Some(stats))) = h.join() {
                stats_map.insert(u.to_string(), stats);
            }
        }
    });

    rank_nodes_from_stats(all_nodes, &stats_map, excluded)
}

pub fn prepare_live_conf(
    mut conf_obj: Value,
    p_token: &str,
    user_id: &str,
    app_id: &str,
    req_channel: &str,
) -> Value {
    let area = conf_obj["game"]["area"].as_str().unwrap_or("").trim().to_lowercase();
    if let Some(user_obj) = conf_obj.get_mut("user").and_then(Value::as_object_mut) {
        if !p_token.trim().is_empty() {
            user_obj.insert("token".to_string(), json!(p_token.trim()));
        }
        if !user_id.trim().is_empty() {
            user_obj.insert("id".to_string(), json!(user_id.trim()));
        }
        if !app_id.trim().is_empty() {
            user_obj.insert("app_id".to_string(), json!(app_id.trim()));
        }
        if !req_channel.trim().is_empty() {
            user_obj.insert("reqChannel".to_string(), json!(req_channel.trim()));
        }
    }

    let Some(srv) = conf_obj.get_mut("server").and_then(Value::as_object_mut) else {
        return conf_obj;
    };

    let all_nodes = srv.get("allNode").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut candidate_uris: BTreeSet<String> = all_nodes
        .iter()
        .filter_map(|n| n["node"].as_str().map(str::to_string))
        .collect();

    if let Some(geo_obj) = srv.get("geo").and_then(Value::as_object) {
        for (gk, gv) in geo_obj.iter().filter(|(gk, _)| gk.eq_ignore_ascii_case(&area)) {
            let _ = gk;
            if let Some(arr) = gv.as_array() {
                candidate_uris.extend(
                    arr.iter()
                        .filter_map(Value::as_str)
                        .filter(|u| !u.is_empty() && *u != "direct")
                        .map(str::to_string),
                );
            }
        }
    }

    let excluded = node_selection()
        .lock()
        .ok()
        .and_then(|g| g.excluded_by_area.get(&area).cloned())
        .unwrap_or_default();

    let mut chosen_uri = srv
        .get("tcp")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    if let Some(ranked) = (!candidate_uris.is_empty())
        .then(|| probe_and_rank_nodes(all_nodes, &candidate_uris, &excluded))
        .flatten()
    {
        if let Some(first_uri) = ranked.first().and_then(|n| n["node"].as_str()) {
            chosen_uri = first_uri.to_string();
            srv.insert("tcp".to_string(), json!([first_uri]));
        }
        let live_uris: Vec<String> = ranked
            .iter()
            .filter_map(|n| n["node"].as_str().map(str::to_string))
            .collect();
        if !area.is_empty() && !live_uris.is_empty() {
            srv.insert("geo".to_string(), minimal_region_geo(&area, &live_uris));
        }
        // If all non-tproxy nodes were previously excluded and we wrapped around, reset exclusion list
        if !excluded.is_empty() && excluded.iter().any(|e| e == &chosen_uri) {
            if let Ok(mut g) = node_selection().lock() {
                g.excluded_by_area.remove(&area);
            }
        }
        srv.insert("allNode".to_string(), Value::Array(ranked));
    }

    if !chosen_uri.is_empty() {
        if let Ok(mut g) = node_selection().lock() {
            g.current_uri = chosen_uri;
        }
    }

    conf_obj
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
        // Simulated soft-router TProxy false positive (1.4ms median, 3.0ms spike)
        stats.insert(
            "s5://u:p@162.128.87.215:5438".to_string(),
            NodeProbeStats::from_samples(vec![3.0, 1.4, 1.4], 3).unwrap(),
        );
        // Node with 1 dropped probe out of 3
        stats.insert(
            "s5://u:p@117.50.29.210:5438".to_string(),
            NodeProbeStats::from_samples(vec![28.0, 29.0], 3).unwrap(),
        );
        // Stable node with 0 loss and low jitter
        stats.insert(
            "s5://u:p@117.50.29.143:5438".to_string(),
            NodeProbeStats::from_samples(vec![34.0, 35.0, 34.5], 3).unwrap(),
        );

        let ranked = rank_nodes_from_stats(nodes.clone(), &stats, &[]).expect("ranked");
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0]["node"].as_str(), Some("s5://u:p@117.50.29.143:5438"));
        assert_eq!(ranked[1]["node"].as_str(), Some("s5://u:p@117.50.29.210:5438"));

        // Excluding the #1 node rotates to #2
        let rotated = rank_nodes_from_stats(
            nodes,
            &stats,
            &["s5://u:p@117.50.29.143:5438".to_string()],
        )
        .expect("rotated");
        assert_eq!(rotated[0]["node"].as_str(), Some("s5://u:p@117.50.29.210:5438"));
    }

    #[test]
    fn test_node_uri_endpoint_redacts_creds() {
        assert_eq!(
            node_uri_endpoint("s5://USER123:PASS456@113.31.99.166:5438"),
            "113.31.99.166:5438"
        );
    }
}
