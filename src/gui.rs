use crate::http_request;
use crate::login::{has_login_browser, run_browser_login_popup};
use crate::types::{AccountSnapshot, DaemonSnapshot, ProfileSummary, CONTINENT_ORDER};
use adw::prelude::*;
use gtk4 as gtk;
use gtk4::{gio, glib};
use serde_json::{json, Value};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const APP_ID: &str = "io.github.asabalazy.leinux";

#[derive(Clone, Copy, PartialEq, Eq)]
enum BusyOp {
    Starting,
    Stopping,
    SwitchingNode,
    AccountToggle,
    LoginPopup,
    RefreshNodes,
    RestartService,
}

#[derive(Clone, Copy)]
enum CheckMode {
    None,
    OkBool,
    CodeZero,
    StopAcc,
    SaveToken,
}

struct WorkerTask {
    path: &'static str,
    body: Value,
    timeout_ms: u64,
    check: CheckMode,
    busy: Option<BusyOp>,
    refresh_acct: bool,
    reset_rev: bool,
    ok_toast: Option<String>,
    err_toast: &'static str,
    wait_ms: u64,
    snapshot_after: bool,
}

impl WorkerTask {
    fn post(path: &'static str, body: Value, timeout_ms: u64) -> Self {
        Self {
            path, body, timeout_ms, check: CheckMode::None, busy: None, refresh_acct: false,
            reset_rev: false, ok_toast: None, err_toast: "", wait_ms: 0, snapshot_after: true,
        }
    }
    fn check(mut self, c: CheckMode, err: &'static str) -> Self { self.check = c; self.err_toast = err; self }
    fn busy(mut self, op: BusyOp) -> Self { self.busy = Some(op); self }
    fn acct(mut self) -> Self { self.refresh_acct = true; self }
    fn reset_rev(mut self) -> Self { self.reset_rev = true; self }
    fn ok(mut self, msg: impl Into<String>) -> Self { self.ok_toast = Some(msg.into()); self }
    fn no_snap(mut self) -> Self { self.snapshot_after = false; self }
    fn wait(mut self, ms: u64) -> Self { self.wait_ms = ms; self }
}

enum WorkerEvent {
    Snapshot(Box<DaemonSnapshot>),
    Toast(String),
    ClearBusy(BusyOp),
}

#[derive(Default)]
struct GuiState {
    snap: DaemonSnapshot,
    profiles: Vec<ProfileSummary>,
    account: AccountSnapshot,
    selected_area: String,
    region_search: String,
    busy: Option<(BusyOp, String)>,
    started_at: Option<Instant>,
    last_sample: Option<(u64, u64, Instant)>,
}

impl GuiState {
    fn is_busy(&self, op: BusyOp) -> bool {
        self.busy.as_ref().is_some_and(|(cur, _)| *cur == op)
    }
}

#[derive(Clone)]
struct SpinButton {
    btn: gtk::Button,
    spinner: adw::Spinner,
    label: gtk::Label,
}

impl SpinButton {
    fn new(text: &str) -> Self {
        let spinner = adw::Spinner::new();
        spinner.set_visible(false);
        let label = gtk::Label::new(Some(text));
        let content = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        content.set_halign(gtk::Align::Center);
        content.append(&spinner);
        content.append(&label);
        let btn = gtk::Button::builder().child(&content).valign(gtk::Align::Center).build();
        Self { btn, spinner, label }
    }

    fn set_state(&self, spinning: bool, text: &str, sensitive: bool) {
        self.spinner.set_visible(spinning);
        self.label.set_text(text);
        self.btn.set_sensitive(sensitive && !spinning);
    }
}

struct Ui {
    state: RefCell<GuiState>,
    suppress: Cell<bool>,
    prefs_open: Cell<bool>,
    active_toast: RefCell<Option<adw::Toast>>,
    cmd_tx: mpsc::Sender<WorkerTask>,
    evt_tx: mpsc::Sender<WorkerEvent>,
    win: adw::ApplicationWindow,
    nav_view: adw::NavigationView,
    window_title: adw::WindowTitle,
    status_icon: gtk::Image,
    status_title: gtk::Label,
    status_sub: gtk::Label,
    main_btn: SpinButton,
    region_row: adw::ActionRow,
    region_val: gtk::Label,
    region_search: gtk::SearchEntry,
    region_list_box: gtk::Box,
    delay_val: gtk::Label,
    loss_val: gtk::Label,
    node_row: adw::ActionRow,
    node_btn: SpinButton,
    speed_val: gtk::Label,
    total_val: gtk::Label,
    iface_val: gtk::Label,
    acct_row: adw::ActionRow,
    acct_btn: SpinButton,
    toasts: adw::ToastOverlay,
    prefs_dialog: adw::PreferencesDialog,
    login_row: adw::ActionRow,
    login_btn: SpinButton,
    token_row: adw::PasswordEntryRow,
    auto_pause_row: adw::SwitchRow,
    dns_entry: adw::EntryRow,
    net_prefs: adw::PreferencesGroup,
    refresh_nodes_btn: SpinButton,
    restart_btn: SpinButton,
    repair_btn: gtk::Button,
    cleanup_btn: gtk::Button,
}

fn format_bytes(bytes: f64, decimals: usize) -> String {
    let n = bytes.max(0.0);
    if n < 1024.0 {
        format!("{:.0} B", n.round())
    } else if n < 1_048_576.0 {
        format!("{:.*} KB", decimals, n / 1024.0)
    } else if n < 1_073_741_824.0 {
        format!("{:.*} MB", decimals, n / 1_048_576.0)
    } else {
        format!("{:.*} GB", decimals, n / 1_073_741_824.0)
    }
}

fn value_row(title: &str) -> (adw::ActionRow, gtk::Label) {
    let row = adw::ActionRow::builder().title(title).build();
    let val = gtk::Label::new(Some("—"));
    val.set_css_classes(&["dim-label", "numeric"]);
    row.add_suffix(&val);
    (row, val)
}

fn spin_row(title: &str, subtitle: &str, label: &str) -> (adw::ActionRow, SpinButton) {
    let row = adw::ActionRow::builder().title(title).subtitle(subtitle).build();
    let sbtn = SpinButton::new(label);
    row.add_suffix(&sbtn.btn);
    (row, sbtn)
}

fn btn_row(title: &str, subtitle: &str, label: &str) -> (adw::ActionRow, gtk::Button) {
    let row = adw::ActionRow::builder().title(title).subtitle(subtitle).build();
    let btn = gtk::Button::builder().label(label).valign(gtk::Align::Center).build();
    row.add_suffix(&btn);
    (row, btn)
}

fn fetch_snapshot(known_rev: u64, include_account: bool) -> Option<DaemonSnapshot> {
    let path = format!("/api/status?known_rev={known_rev}&include_account={}", u8::from(include_account));
    http_request("GET", &path, None, if include_account { 6000 } else { 2500 })
        .ok()
        .and_then(|v| serde_json::from_value(v).ok())
}

fn run_worker_task(t: WorkerTask, evt_tx: &mpsc::Sender<WorkerEvent>, known_rev: &mut u64) {
    let toast = |msg: String| {
        if !msg.is_empty() {
            let _ = evt_tx.send(WorkerEvent::Toast(msg));
        }
    };
    let resp = http_request("POST", t.path, Some(&t.body), t.timeout_ms);
    if t.wait_ms > 0 {
        thread::sleep(Duration::from_millis(t.wait_ms));
    }
    match (t.check, resp) {
        (CheckMode::None, _) => {
            if let Some(m) = t.ok_toast {
                toast(m);
            }
        }
        (CheckMode::OkBool, Ok(r)) if r["ok"].as_bool() == Some(true) => {
            if let Some(m) = t.ok_toast {
                toast(r["msg"].as_str().map(str::to_string).unwrap_or(m));
            }
        }
        (CheckMode::OkBool, Ok(r)) => toast(r["msg"].as_str().unwrap_or(t.err_toast).to_string()),
        (CheckMode::CodeZero, Ok(r)) if r["code"].as_i64() == Some(0) => {}
        (CheckMode::CodeZero, Ok(r)) => toast(r["msg"].as_str().unwrap_or(t.err_toast).to_string()),
        (CheckMode::StopAcc, Ok(r)) if r["local_only"].as_bool() == Some(true) || r["code"].as_i64() == Some(0) => {}
        (CheckMode::StopAcc, Ok(r)) => {
            toast(format!("已断开隧道，但暂停时长失败：{}", r["msg"].as_str().unwrap_or("请检查账号状态")));
        }
        (CheckMode::SaveToken, Ok(r)) => toast(
            if r["response"]["code"].as_i64() == Some(0) {
                "凭证验证通过，已完成绑定与同步"
            } else {
                "已写入凭证，但官网校验未通过"
            }
            .to_string(),
        ),
        (_, Err(_)) => toast(t.err_toast.to_string()),
    }
    if t.reset_rev {
        *known_rev = 0;
    }
    if t.snapshot_after {
        if let Some(snap) = fetch_snapshot(*known_rev, t.refresh_acct) {
            *known_rev = snap.profiles_rev;
            let _ = evt_tx.send(WorkerEvent::Snapshot(Box::new(snap)));
        }
    }
    if let Some(op) = t.busy {
        let _ = evt_tx.send(WorkerEvent::ClearBusy(op));
    }
}

fn spawn_worker(cmd_rx: mpsc::Receiver<WorkerTask>, evt_tx: mpsc::Sender<WorkerEvent>) {
    thread::spawn(move || {
        let (mut known_rev, mut ticks) = (0u64, 0u64);
        let mut last_poll = Instant::now() - Duration::from_secs(10);
        loop {
            while let Ok(task) = cmd_rx.try_recv() {
                run_worker_task(task, &evt_tx, &mut known_rev);
            }
            if last_poll.elapsed() >= Duration::from_secs(2) {
                if let Some(snap) = fetch_snapshot(known_rev, ticks.is_multiple_of(30)) {
                    known_rev = snap.profiles_rev;
                    let _ = evt_tx.send(WorkerEvent::Snapshot(Box::new(snap)));
                }
                ticks += 1;
                last_poll = Instant::now();
            }
            thread::sleep(Duration::from_millis(60));
        }
    });
}

fn build_ui(
    app: &adw::Application,
    cmd_tx: mpsc::Sender<WorkerTask>,
    evt_tx: mpsc::Sender<WorkerEvent>,
) -> Rc<Ui> {
    let win = adw::ApplicationWindow::builder()
        .application(app)
        .title("Leinux")
        .icon_name(APP_ID)
        .default_width(440)
        .default_height(700)
        .build();

    let window_title = adw::WindowTitle::new("Leinux", "");
    let menu = gio::Menu::new();
    menu.append(Some("首选项"), Some("app.preferences"));
    menu.append(Some("退出"), Some("app.quit"));
    let header = adw::HeaderBar::new();
    header.set_title_widget(Some(&window_title));
    header.pack_end(
        &gtk::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .menu_model(&menu)
            .primary(true)
            .tooltip_text("主菜单")
            .build(),
    );

    let status_icon = gtk::Image::builder().icon_name("io.github.asabalazy.leinux-symbolic").pixel_size(84).build();
    status_icon.add_css_class("dim-label");
    let status_title = gtk::Label::new(Some("未加速"));
    status_title.add_css_class("title-1");
    let status_sub = gtk::Label::new(Some("非官方的雷神加速器 Linux 客户端"));
    status_sub.add_css_class("dim-label");

    let main_btn = SpinButton::new("启动加速");
    main_btn.btn.set_halign(gtk::Align::Center);
    main_btn.btn.set_margin_top(6);
    main_btn.btn.set_css_classes(&["pill", "suggested-action"]);

    let hero = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(8).halign(gtk::Align::Center).margin_top(16).margin_bottom(8).build();
    for w in [status_icon.upcast_ref::<gtk::Widget>(), status_title.upcast_ref(), status_sub.upcast_ref(), main_btn.btn.upcast_ref()] {
        hero.append(w);
    }

    let region_row = adw::ActionRow::builder().title("加速区服").activatable(true).build();
    let region_val = gtk::Label::new(Some("未选择"));
    region_val.add_css_class("dim-label");
    region_row.add_suffix(&region_val);
    region_row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    let region_group = adw::PreferencesGroup::new();
    region_group.add(&region_row);

    let (delay_row, delay_val) = value_row("节点延迟");
    let (loss_row, loss_val) = value_row("丢包率");
    let (node_row, node_btn) = spin_row("当前节点", "—", "切换节点");
    node_btn.set_state(false, "切换节点", false);
    let (speed_row, speed_val) = value_row("实时速率");
    let (total_row, total_val) = value_row("累计流量");
    let (iface_row, iface_val) = value_row("隧道");
    let conn_group = adw::PreferencesGroup::builder().title("连接").build();
    for r in [&delay_row, &loss_row, &node_row, &speed_row, &total_row, &iface_row] {
        conn_group.add(r);
    }

    let (acct_row, acct_btn) = spin_row("—", "正在读取账号…", "恢复时长");
    let acct_group = adw::PreferencesGroup::builder().title("雷神账号").build();
    acct_group.add(&acct_row);

    let col = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(20).margin_top(8).margin_start(24).margin_end(24).margin_bottom(24).build();
    for w in [hero.upcast_ref::<gtk::Widget>(), region_group.upcast_ref(), conn_group.upcast_ref(), acct_group.upcast_ref()] {
        col.append(w);
    }
    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&adw::Clamp::builder().maximum_size(560).child(&col).build())
        .build();
    let view = adw::ToolbarView::new();
    view.add_top_bar(&header);
    view.set_content(Some(&scroller));
    let main_page = adw::NavigationPage::builder().title("Leinux").tag("main").child(&view).build();

    let region_search = gtk::SearchEntry::builder().placeholder_text("搜索地区、大洲或缩写（如 jp、hk）…").hexpand(true).build();
    let search_box = gtk::Box::builder().margin_top(6).margin_bottom(10).margin_start(24).margin_end(24).build();
    search_box.append(&region_search);
    let region_list_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(18)
        .margin_top(8)
        .margin_start(24)
        .margin_end(24)
        .margin_bottom(24)
        .build();
    let region_scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .child(&adw::Clamp::builder().maximum_size(560).child(&region_list_box).build())
        .build();
    let region_view = adw::ToolbarView::new();
    region_view.add_top_bar(&adw::HeaderBar::new());
    region_view.add_top_bar(&adw::Clamp::builder().maximum_size(560).child(&search_box).build());
    region_view.set_content(Some(&region_scroller));
    let region_page = adw::NavigationPage::builder().title("选择加速区服").tag("regions").child(&region_view).build();

    let nav_view = adw::NavigationView::new();
    nav_view.add(&main_page);
    nav_view.add(&region_page);

    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&nav_view));
    win.set_content(Some(&toasts));

    let (login_row, login_btn) = spin_row("网页一键登录", "弹出官方小窗口登录，自动提取凭证并绑定本机", "打开登录窗");
    login_btn.btn.add_css_class("suggested-action");
    let token_row = adw::PasswordEntryRow::builder().title("手动填入 Token（备用）").show_apply_button(true).build();
    let auto_pause_row = adw::SwitchRow::builder().title("停止加速时暂停时长").subtitle("关机或停止服务时同样生效").build();
    let acct_prefs = adw::PreferencesGroup::builder().title("雷神账号").build();
    acct_prefs.add(&login_row);
    acct_prefs.add(&token_row);
    acct_prefs.add(&auto_pause_row);

    let dns_entry = adw::EntryRow::builder().title("直连 DNS").show_apply_button(true).build();
    let net_prefs = adw::PreferencesGroup::builder().title("网络").build();
    net_prefs.add(&dns_entry);

    let (refresh_row, refresh_nodes_btn) = spin_row("同步云端节点", "从雷神云端拉取全部区服最新节点", "同步");
    let (restart_row, restart_btn) = spin_row("重启守护服务", "重启 leinux-core 核心服务", "重启");
    let (repair_row, repair_btn) = btn_row("修复设备绑定", "重新向雷神同步本机设备", "修复");
    let (cleanup_row, cleanup_btn) = btn_row("清理防火墙规则", "移除残留的 iptables 规则", "清理");
    cleanup_btn.add_css_class("destructive-action");
    let maint_prefs = adw::PreferencesGroup::builder().title("维护").build();
    for r in [&refresh_row, &restart_row, &repair_row, &cleanup_row] {
        maint_prefs.add(r);
    }

    let page = adw::PreferencesPage::new();
    page.add(&acct_prefs);
    page.add(&net_prefs);
    page.add(&maint_prefs);
    let prefs_dialog = adw::PreferencesDialog::builder().title("首选项").build();
    prefs_dialog.add(&page);

    Rc::new(Ui {
        state: RefCell::new(GuiState::default()),
        suppress: Cell::new(false),
        prefs_open: Cell::new(false),
        active_toast: RefCell::new(None),
        cmd_tx,
        evt_tx,
        win,
        nav_view,
        window_title,
        status_icon,
        status_title,
        status_sub,
        main_btn,
        region_row,
        region_val,
        region_search,
        region_list_box,
        delay_val,
        loss_val,
        node_row,
        node_btn,
        speed_val,
        total_val,
        iface_val,
        acct_row,
        acct_btn,
        toasts,
        prefs_dialog,
        login_row,
        login_btn,
        token_row,
        auto_pause_row,
        dns_entry,
        net_prefs,
        refresh_nodes_btn,
        restart_btn,
        repair_btn,
        cleanup_btn,
    })
}

impl Ui {
    fn send(&self, task: WorkerTask) {
        let _ = self.cmd_tx.send(task);
    }

    fn set_busy(&self, op: BusyOp, label: &str) {
        let mut st = self.state.borrow_mut();
        st.busy = Some((op, label.to_string()));
        self.refresh_hero(&st);
        self.refresh_spinners(&st);
    }

    fn clear_busy(&self, op: BusyOp) {
        let mut st = self.state.borrow_mut();
        if st.is_busy(op) {
            st.busy = None;
            self.refresh_hero(&st);
            self.refresh_spinners(&st);
        }
    }

    fn dismiss_toast(&self) {
        if let Some(prev) = self.active_toast.borrow_mut().take() {
            prev.dismiss();
        }
    }

    fn toast(&self, msg: &str) {
        self.dismiss_toast();
        let t = adw::Toast::builder().title(msg).priority(adw::ToastPriority::High).timeout(3).build();
        *self.active_toast.borrow_mut() = Some(t.clone());
        if self.prefs_open.get() {
            self.prefs_dialog.add_toast(t);
        } else {
            self.toasts.add_toast(t);
        }
    }

    fn refresh_hero(&self, st: &GuiState) {
        let can_op = st.snap.service_active && !st.profiles.is_empty();
        match st.busy {
            Some((BusyOp::Starting, ref target)) => {
                self.status_icon.set_css_classes(&["accent"]);
                self.status_title.set_text("正在连接");
                self.status_sub.set_text(&format!("正在恢复时长并连接 {target}…"));
                self.main_btn.btn.set_css_classes(&["pill", "suggested-action"]);
                self.main_btn.set_state(true, "连接中…", false);
                return;
            }
            Some((BusyOp::Stopping, _)) => {
                self.status_title.set_text("正在断开");
                self.status_sub.set_text("正在断开隧道并暂停时长…");
                self.main_btn.btn.set_css_classes(&["pill", "destructive-action"]);
                self.main_btn.set_state(true, "断开中…", false);
                return;
            }
            _ => {}
        }
        if st.snap.is_accelerating {
            let name = st
                .profiles
                .iter()
                .find(|p| p.area == st.snap.active_area)
                .map_or(st.snap.active_area.as_str(), |p| p.name.as_str());
            let s = st.started_at.map_or(0, |t| t.elapsed().as_secs());
            let hms = format!("{:02}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60);
            let sub = if st.snap.scoped_procs > 0 { format!("{name} · 进程专享 · {hms}") } else { format!("{name} · {hms}") };
            self.status_icon.set_css_classes(&["accent"]);
            self.status_title.set_text("已加速");
            self.status_sub.set_text(&sub);
            self.main_btn.btn.set_css_classes(&["pill", "destructive-action"]);
            self.main_btn.set_state(false, "停止加速", can_op);
        } else {
            self.status_icon.set_css_classes(&["dim-label"]);
            self.status_title.set_text(if st.snap.service_active { "未加速" } else { "服务未运行" });
            self.status_sub.set_text("非官方的雷神加速器 Linux 客户端");
            self.main_btn.btn.set_css_classes(&["pill", "suggested-action"]);
            self.main_btn.set_state(false, "启动加速", can_op);
        }
    }

    fn refresh_spinners(&self, st: &GuiState) {
        let a = &st.account;
        let (login_busy, acct_busy) = (st.is_busy(BusyOp::LoginPopup), st.is_busy(BusyOp::AccountToggle));
        if a.configured && a.valid {
            self.acct_btn.set_state(acct_busy, if acct_busy { "处理中…" } else if a.paused { "恢复时长" } else { "暂停时长" }, true);
            self.login_btn.set_state(login_busy, if login_busy { "等待登录…" } else { "重新登录" }, true);
        } else {
            let (m_lbl, p_lbl) = if a.configured { ("重新登录", "重新登录") } else { ("登录账号", "打开登录窗") };
            self.acct_btn.set_state(login_busy, if login_busy { "等待登录…" } else { m_lbl }, true);
            self.login_btn.set_state(login_busy, if login_busy { "等待登录…" } else { p_lbl }, true);
        }
        let can_sw = st.snap.is_accelerating && !st.is_busy(BusyOp::Starting) && !st.is_busy(BusyOp::Stopping);
        for (btn, op, idle, busy, sens) in [
            (&self.refresh_nodes_btn, BusyOp::RefreshNodes, "同步", "同步中…", true),
            (&self.restart_btn, BusyOp::RestartService, "重启", "重启中…", true),
            (&self.node_btn, BusyOp::SwitchingNode, "切换节点", "切换中…", can_sw),
        ] {
            let b = st.is_busy(op);
            btn.set_state(b, if b { busy } else { idle }, sens);
        }
    }

    fn update_region_row(&self, st: &GuiState) {
        if let Some(p) = st.profiles.iter().find(|p| p.area == st.selected_area) {
            self.region_row.set_subtitle(&format!("{} · {} 个节点", p.continent, p.node_count));
            self.region_val.set_text(&p.name);
        } else {
            self.region_row.set_subtitle("");
            self.region_val.set_text("未选择");
        }
    }

    fn rebuild_region_list(self: &Rc<Self>) {
        while let Some(child) = self.region_list_box.first_child() {
            self.region_list_box.remove(&child);
        }
        let (profiles, selected, query) = {
            let st = self.state.borrow();
            (st.profiles.clone(), st.selected_area.clone(), st.region_search.trim().to_ascii_lowercase())
        };
        let mut shown = 0usize;
        for cont in CONTINENT_ORDER {
            let items: Vec<&ProfileSummary> = profiles
                .iter()
                .filter(|p| {
                    p.continent == cont
                        && (query.is_empty()
                            || p.name.to_ascii_lowercase().contains(&query)
                            || p.area.to_ascii_lowercase().contains(&query)
                            || p.continent.to_ascii_lowercase().contains(&query))
                })
                .collect();
            if items.is_empty() {
                continue;
            }
            let grp = adw::PreferencesGroup::builder().title(cont).build();
            for p in items {
                let row = adw::ActionRow::builder()
                    .title(&p.name)
                    .subtitle(format!("{} · {} 个节点", p.area.to_uppercase(), p.node_count))
                    .activatable(true)
                    .build();
                if p.area == selected {
                    let chk = gtk::Image::from_icon_name("object-select-symbolic");
                    chk.add_css_class("accent");
                    row.add_suffix(&chk);
                }
                let u = Rc::clone(self);
                let (area, name) = (p.area.clone(), p.name.clone());
                row.connect_activated(move |_| u.select_region(&area, &name));
                grp.add(&row);
                shown += 1;
            }
            self.region_list_box.append(&grp);
        }
        if shown == 0 {
            self.region_list_box.append(
                &adw::StatusPage::builder()
                    .icon_name("system-search-symbolic")
                    .title("未找到匹配区服")
                    .description("可尝试搜索其他地区名称、大洲或区服缩写")
                    .vexpand(true)
                    .build(),
            );
        }
    }

    fn open_region_page(self: &Rc<Self>) {
        self.suppress.set(true);
        self.state.borrow_mut().region_search.clear();
        self.region_search.set_text("");
        self.suppress.set(false);
        self.rebuild_region_list();
        if self.nav_view.visible_page().and_then(|p| p.tag()).as_deref() != Some("regions") {
            self.nav_view.push_by_tag("regions");
        }
    }

    fn select_region(&self, area: &str, name: &str) {
        let switch = {
            let mut st = self.state.borrow_mut();
            st.selected_area = area.to_string();
            self.update_region_row(&st);
            self.refresh_hero(&st);
            st.snap.is_accelerating && st.snap.active_area != area
        };
        let _ = self.nav_view.pop();
        self.send(WorkerTask::post("/api/account/save-token", json!({"last_area": area}), 3000).no_snap());
        if switch {
            self.start_area(area.to_string(), name);
        }
    }

    fn apply_snapshot(self: &Rc<Self>, mut snap: DaemonSnapshot) {
        let mut st = self.state.borrow_mut();
        let profiles_updated = snap.profiles.is_some();
        if let Some(p) = snap.profiles.take() {
            st.profiles = p;
        }
        if let Some(a) = snap.account.take() {
            st.account = a;
        }
        self.window_title.set_subtitle(&if snap.service_active { String::new() } else { format!("服务异常（{}）", snap.service_state) });

        if snap.is_accelerating {
            st.started_at.get_or_insert_with(Instant::now);
            let now = Instant::now();
            if let Some((prx, ptx, pts)) = st.last_sample {
                let dt = now.duration_since(pts).as_secs_f64();
                if dt > 0.1 {
                    let rx = snap.rx_bytes.saturating_sub(prx) as f64 / dt;
                    let tx = snap.tx_bytes.saturating_sub(ptx) as f64 / dt;
                    self.speed_val.set_text(&format!("↓ {}/s  ↑ {}/s", format_bytes(rx, 0), format_bytes(tx, 0)));
                }
            }
            st.last_sample = Some((snap.rx_bytes, snap.tx_bytes, now));
            self.delay_val.set_text(&if snap.net_delay > 0 { format!("{} ms", snap.net_delay) } else { "—".into() });
            self.loss_val.set_text(&format!("{} %", snap.loss_rate));
            self.node_row.set_subtitle(if snap.active_node.is_empty() { "已连接" } else { &snap.active_node });
        } else {
            st.started_at = None;
            st.last_sample = None;
            for lbl in [&self.speed_val, &self.delay_val, &self.loss_val] {
                lbl.set_text("—");
            }
            self.node_row.set_subtitle("—");
        }
        self.total_val.set_text(&format_bytes((snap.rx_bytes + snap.tx_bytes) as f64, 1));
        self.iface_val.set_text(&if snap.traffic_iface.is_empty() {
            snap.udp_6066.clone()
        } else if snap.scoped_procs > 0 {
            format!("进程专享 · {} · {}", snap.traffic_iface, snap.udp_6066)
        } else {
            format!("{} · {}", snap.traffic_iface, snap.udp_6066)
        });

        if snap.is_accelerating && !snap.active_area.is_empty() {
            st.selected_area = snap.active_area.clone();
        } else if st.selected_area.is_empty() && !snap.last_area.is_empty() && st.profiles.iter().any(|p| p.area == snap.last_area) {
            st.selected_area = snap.last_area.clone();
        } else if !st.profiles.is_empty() && !st.profiles.iter().any(|p| p.area == st.selected_area) {
            st.selected_area = st.profiles[0].area.clone();
        }
        self.update_region_row(&st);

        st.snap = snap;
        let a = &st.account;
        let (title, sub, login_sub, suggest, expired) = match (a.configured, a.valid) {
            (true, true) => (
                format!("{} 小时 {} 分", a.hours, a.mins),
                if a.paused { "时长已暂停" } else { "时长计时中" },
                format!("已绑定：{}（{}）", a.sub_text, a.token_hint),
                false,
                false,
            ),
            (true, false) => (
                "账号凭证已失效".into(),
                "点击右侧重新登录，自动刷新凭证与绑定",
                format!("当前凭证已过期（{}），请重新登录", a.token_hint),
                true,
                true,
            ),
            _ => (
                "未登录雷神账号".into(),
                "点击右侧弹出登录小窗口，自动完成绑定与同步",
                "弹出官方小窗口登录，自动提取凭证并绑定本机".into(),
                true,
                false,
            ),
        };
        self.acct_row.set_title(&title);
        self.acct_row.set_subtitle(sub);
        self.login_row.set_subtitle(&login_sub);
        if suggest { self.login_btn.btn.add_css_class("suggested-action"); } else { self.login_btn.btn.remove_css_class("suggested-action"); }
        if expired { self.token_row.add_css_class("error"); } else { self.token_row.remove_css_class("error"); }
        self.token_row.set_title(if expired { "手动填入 Token（凭证已失效）" } else { "手动填入 Token（备用）" });

        self.auto_pause_row.set_active(a.auto_pause_on_stop);
        let gw = if a.detected_gateway_dns.is_empty() { "223.5.5.5:53" } else { &a.detected_gateway_dns };
        self.net_prefs.set_description(Some(&format!("留空则使用网关 DNS（{gw}）")));
        if !self.dns_entry.has_focus() && self.dns_entry.text() != a.custom_dns {
            self.dns_entry.set_text(&a.custom_dns);
        }
        self.refresh_spinners(&st);
        self.refresh_hero(&st);
        drop(st);
        if profiles_updated && self.nav_view.visible_page().and_then(|p| p.tag()).as_deref() == Some("regions") {
            self.rebuild_region_list();
        }
    }

    fn start_area(&self, area: String, name: &str) {
        self.set_busy(BusyOp::Starting, name);
        self.send(
            WorkerTask::post("/api/acc/start", json!({"area": area, "recover": true}), 12000)
                .check(CheckMode::OkBool, "启动加速失败，请检查守护服务状态")
                .busy(BusyOp::Starting)
                .acct(),
        );
    }

    fn stop_acc(&self) {
        self.set_busy(BusyOp::Stopping, "");
        self.send(
            WorkerTask::post("/api/account/pause", json!({}), 8000)
                .check(CheckMode::StopAcc, "停止加速失败")
                .busy(BusyOp::Stopping)
                .acct(),
        );
    }

    fn save_token_task(token: String, auto_pause: bool) -> WorkerTask {
        WorkerTask::post("/api/account/save-token", json!({"account_token": token, "auto_pause_on_stop": auto_pause}), 15000)
            .check(CheckMode::SaveToken, "保存凭证失败")
            .busy(BusyOp::LoginPopup)
            .acct()
    }

    fn start_popup_login(&self, open_prefs: bool) {
        if !has_login_browser() {
            if open_prefs {
                self.dismiss_toast();
                self.prefs_open.set(true);
                self.prefs_dialog.present(Some(&self.win));
            }
            return self.toast("未检测到可用浏览器（Chromium / Firefox），请手动填入 Token");
        }
        let (ap, tx, evt_tx) = (self.auto_pause_row.is_active(), self.cmd_tx.clone(), self.evt_tx.clone());
        self.set_busy(BusyOp::LoginPopup, "");
        thread::spawn(move || match run_browser_login_popup() {
            Ok(token) => { let _ = tx.send(Self::save_token_task(token, ap)); }
            Err(msg) => {
                let _ = evt_tx.send(WorkerEvent::ClearBusy(BusyOp::LoginPopup));
                let _ = evt_tx.send(WorkerEvent::Toast(msg));
            }
        });
    }

    fn on_click(self: &Rc<Self>, btn: &gtk::Button, f: impl Fn(&Rc<Self>) + 'static) {
        let u = Rc::clone(self);
        btn.connect_clicked(move |_| f(&u));
    }

    fn bind_signals(self: &Rc<Self>, app: &adw::Application) {
        let prefs_act = gio::SimpleAction::new("preferences", None);
        let u = Rc::clone(self);
        prefs_act.connect_activate(move |_, _| {
            u.dismiss_toast();
            u.prefs_open.set(true);
            u.prefs_dialog.present(Some(&u.win));
        });
        app.add_action(&prefs_act);
        let quit_act = gio::SimpleAction::new("quit", None);
        let a = app.clone();
        quit_act.connect_activate(move |_, _| a.quit());
        app.add_action(&quit_act);
        for (act, key) in [("app.preferences", "<Primary>comma"), ("app.quit", "<Primary>q"), ("window.close", "<Primary>w")] {
            app.set_accels_for_action(act, &[key]);
        }

        let u = Rc::clone(self);
        self.prefs_dialog.connect_closed(move |_| {
            u.dismiss_toast();
            u.prefs_open.set(false);
        });

        let u = Rc::clone(self);
        self.region_row.connect_activated(move |_| u.open_region_page());

        let u = Rc::clone(self);
        self.region_search.connect_search_changed(move |entry| {
            if u.suppress.get() { return; }
            u.state.borrow_mut().region_search = entry.text().to_string();
            u.rebuild_region_list();
        });

        self.on_click(&self.main_btn.btn, |u| {
            let (is_acc, picked) = {
                let st = u.state.borrow();
                (st.snap.is_accelerating, st.profiles.iter().find(|p| p.area == st.selected_area).cloned())
            };
            if is_acc {
                u.stop_acc();
            } else if let Some(p) = picked {
                u.start_area(p.area, &p.name);
            } else {
                u.open_region_page();
                u.toast("请先选择加速区服");
            }
        });
        self.on_click(&self.node_btn.btn, |u| {
            u.set_busy(BusyOp::SwitchingNode, "");
            u.send(WorkerTask::post("/api/acc/switch-node", json!({}), 15000).check(CheckMode::OkBool, "切换节点失败").busy(BusyOp::SwitchingNode));
        });
        self.on_click(&self.acct_btn.btn, |u| {
            let (cfg, valid, paused, acc) = {
                let st = u.state.borrow();
                (st.account.configured, st.account.valid, st.account.paused, st.snap.is_accelerating)
            };
            if !cfg || !valid {
                u.start_popup_login(true);
            } else if !paused && acc {
                u.stop_acc();
            } else {
                u.set_busy(BusyOp::AccountToggle, "");
                let (ep, err) = if paused { ("/api/account/recover", "恢复时长失败") } else { ("/api/account/pause", "暂停时长失败") };
                u.send(WorkerTask::post(ep, json!({}), 8000).check(CheckMode::CodeZero, err).busy(BusyOp::AccountToggle).acct());
            }
        });
        self.on_click(&self.login_btn.btn, |u| u.start_popup_login(false));
        self.on_click(&self.refresh_nodes_btn.btn, |u| {
            u.set_busy(BusyOp::RefreshNodes, "");
            u.send(WorkerTask::post("/api/profiles/refresh", json!({}), 10000).check(CheckMode::OkBool, "同步云端节点失败").busy(BusyOp::RefreshNodes).reset_rev().ok("已同步云端最新节点池"));
        });
        self.on_click(&self.restart_btn.btn, |u| {
            u.set_busy(BusyOp::RestartService, "");
            u.send(WorkerTask::post("/api/service-restart", json!({}), 10000).busy(BusyOp::RestartService).acct().wait(800).ok("加速守护服务已重启"));
        });
        self.on_click(&self.repair_btn, |u| u.send(WorkerTask::post("/api/device/repair", json!({}), 6000).ok("已执行设备绑定修复").no_snap()));
        self.on_click(&self.cleanup_btn, |u| u.send(WorkerTask::post("/api/cleanup-net", json!({}), 5000).ok("已清理残留防火墙规则")));

        let u = Rc::clone(self);
        self.token_row.connect_apply(move |row| {
            let token = row.text().trim().to_string();
            if token.is_empty() { return u.toast("请粘贴完整的新 Token"); }
            row.set_text("");
            u.set_busy(BusyOp::LoginPopup, "");
            u.send(Self::save_token_task(token, u.auto_pause_row.is_active()));
        });
        let u = Rc::clone(self);
        self.auto_pause_row.connect_active_notify(move |row| {
            if !u.suppress.get() {
                u.send(WorkerTask::post("/api/account/save-token", json!({"auto_pause_on_stop": row.is_active()}), 4000).no_snap());
            }
        });
        let u = Rc::clone(self);
        self.dns_entry.connect_apply(move |row| {
            let dns = row.text().trim().to_string();
            let msg = if dns.is_empty() { "已恢复使用默认网关 DNS".into() } else { format!("已保存直连 DNS：{dns}") };
            u.send(WorkerTask::post("/api/account/save-token", json!({"custom_dns": dns}), 5000).ok(msg).reset_rev().acct());
        });
    }
}

pub fn run_gui() {
    let app = adw::Application::builder().application_id(APP_ID).build();
    app.connect_activate(|app| {
        if let Some(win) = app.active_window() {
            return win.present();
        }
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (evt_tx, evt_rx) = mpsc::channel();
        spawn_worker(cmd_rx, evt_tx.clone());
        let ui = build_ui(app, cmd_tx, evt_tx);
        ui.bind_signals(app);

        let u = Rc::clone(&ui);
        glib::timeout_add_local(Duration::from_millis(250), move || {
            if u.state.borrow().started_at.is_some() {
                u.refresh_hero(&u.state.borrow());
            }
            while let Ok(evt) = evt_rx.try_recv() {
                match evt {
                    WorkerEvent::Toast(msg) => u.toast(&msg),
                    WorkerEvent::ClearBusy(op) => u.clear_busy(op),
                    WorkerEvent::Snapshot(snap) => {
                        u.suppress.set(true);
                        u.apply_snapshot(*snap);
                        u.suppress.set(false);
                    }
                }
            }
            glib::ControlFlow::Continue
        });
        ui.win.present();
    });
    app.run_with_args::<&str>(&[]);
}
