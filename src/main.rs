//! LC Menubar: Laravel Cloud deployments, metrics and spend in the macOS menu bar.

mod api;
mod changelog;
mod charts;
mod menu_views;
mod model;
mod poller;
mod settings;
mod system;
mod updater;
mod vars;
mod windows;

use chrono::{Local, Utc};
use menu_views::{Card, Tone};
use model::{
    Environment, Light, Metrics, Period, Phase, Snapshot, ago, first_line, fmt_count, fmt_pct,
    truncate,
};
use poller::{Command, Credentials};
use serde_json::{Value, json};
use settings::{Account, ProjectSort, Settings, Shared};
use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget};
use tao::window::WindowId;
use tokio::sync::mpsc::UnboundedSender;
use tray_icon::menu::{
    ContextMenu, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu,
    accelerator::Accelerator,
};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};
use windows::WebWindow;

const CLOUD_URL: &str = "https://cloud.laravel.com";
const ENV_ACCOUNT: &str = "env";

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum WinKey {
    Settings,
    Vars(String),
    Logs(String),
    /// Build and deploy log of an environment's latest deployment.
    DeployLog(String),
    Commands(String),
    /// The window offering a new version.
    Update,
}

enum UserEvent {
    Snapshot(Snapshot),
    Menu(MenuEvent),
    Ipc {
        key: WinKey,
        msg: String,
    },
    /// Call `window.<func>(arg)` in a window, if it is still open.
    ToWindow {
        key: WinKey,
        func: &'static str,
        arg: Value,
    },
    AccountAdded {
        id: String,
        name: String,
        token: String,
    },
    /// Development (`LCM_POPUP`): open the menu or an environment submenu.
    DebugPopup(Option<usize>),
    DebugWindow(String),
    /// The range control in an open menu changed.
    SetPeriod(Period),
    /// The organization switch changed (0 = all).
    SetOrg(usize),
    /// Result of an update check; `manual` checks report "up to date" too.
    UpdateChecked {
        result: Result<Option<updater::Release>, String>,
        manual: bool,
    },
    /// An update was installed; quit so the new version can start.
    UpdateInstalled(std::path::PathBuf),
    UpdateFailed(String),
    /// Create the hidden warm-up web view.
    Warm,
    /// Show a window that has not reported `ready` in time.
    ShowWindow(WinKey),
    /// Open a window from code that has no event loop target at hand.
    OpenWindow(WinKey),
}

#[derive(Clone, Debug)]
enum EnvAction {
    Deploy,
    /// Point the environment at a branch and deploy it (`None`: ask for a name).
    SwitchBranch(Option<String>),
    Start,
    Stop,
    Purge,
    RetryJob {
        instance_id: String,
        job_id: String,
        name: String,
    },
    DeleteJob {
        instance_id: String,
        job_id: String,
        name: String,
    },
    /// Delete every failed job of these managed queues (`count` as last seen).
    DeleteAllJobs {
        instance_ids: Vec<String>,
        count: usize,
    },
}

#[derive(Clone, Debug)]
enum Action {
    Refresh,
    OpenUrl(String),
    Copy(String),
    /// Show long text (e.g. a deployment's failure reason) in a dialog.
    ShowText {
        title: String,
        text: String,
    },
    Env {
        env_id: String,
        action: EnvAction,
    },
    Window(WinKey),
    Update,
    About,
    Quit,
}

struct App {
    proxy: EventLoopProxy<UserEvent>,
    poller: UnboundedSender<Command>,
    settings: Shared,
    /// account id → token
    tokens: Arc<RwLock<HashMap<String, String>>>,
    jobs: tokio::runtime::Runtime,
    tray: Option<TrayIcon>,
    actions: HashMap<MenuId, Action>,
    snapshot: Snapshot,
    loading: bool,
    windows: HashMap<WinKey, WebWindow>,
    /// Top-level indexes of environment rows, for the development popup.
    row_paths: Vec<usize>,
    menu: Option<Menu>,
    /// Paths of the current menu's cards and rows, to tell whether a new build
    /// can be applied in place.
    layout: Vec<String>,
    demo: bool,
    /// Hidden web view that keeps WebKit warm (see `WebWindow::warm`).
    warm: Option<windows::WebWindow>,
    /// When the last window started opening (`LCM_TIMING`).
    window_opened_at: Option<std::time::Instant>,
    /// Account ids behind the organization switch segments (index 0 = all).
    org_ids: Vec<Option<String>>,
    /// A newer release, offered at the bottom of the menu.
    update: Option<updater::Release>,
    installing: bool,
}

fn main() {
    if let Some(dir) = std::env::args()
        .skip_while(|a| a != "--preview-cards")
        .nth(1)
    {
        return preview_cards(&dir);
    }
    // `--app-icon <dir>`: write the app icon's iconset PNGs (for packaging).
    if let Some(dir) = std::env::args().skip_while(|a| a != "--app-icon").nth(1) {
        return write_iconset(&dir);
    }
    let mut event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    #[cfg(target_os = "macos")]
    {
        use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
        event_loop.set_activation_policy(ActivationPolicy::Accessory);
    }

    let proxy = event_loop.create_proxy();
    MenuEvent::set_event_handler(Some(move |e| {
        let _ = proxy.send_event(UserEvent::Menu(e));
    }));

    // `--demo`: sample data, no Keychain or network (for UI work).
    let demo = std::env::args().any(|a| a == "--demo");
    let mut loaded = settings::load();
    settings::migrate_login_item();
    loaded.start_at_login = settings::login_item_installed();
    let tokens = if demo {
        HashMap::new()
    } else {
        load_tokens(&mut loaded)
    };
    let settings: Shared = Arc::new(RwLock::new(loaded));
    let tokens = Arc::new(RwLock::new(tokens));

    let proxy = event_loop.create_proxy();
    let poller = if demo {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        std::mem::forget(rx);
        let period = settings.read().unwrap().metrics_period;
        let _ = proxy.send_event(UserEvent::Snapshot(demo_snapshot(period)));
        tx
    } else {
        poller::spawn(
            credentials(&settings, &tokens),
            settings.clone(),
            move |s| {
                let _ = proxy.send_event(UserEvent::Snapshot(s));
            },
        )
    };

    let jobs = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");

    let mut app = App {
        proxy: event_loop.create_proxy(),
        poller,
        settings,
        tokens,
        jobs,
        tray: None,
        actions: HashMap::new(),
        snapshot: Snapshot::default(),
        loading: true,
        windows: HashMap::new(),
        row_paths: vec![],
        menu: None,
        layout: vec![],
        demo,
        window_opened_at: None,
        warm: None,
        org_ids: vec![],
        update: None,
        installing: false,
    };
    if !demo {
        app.schedule_update_checks();
    }
    if let Ok(seq) = std::env::var("LCM_TEST_PERIOD") {
        // Development: change the range (e.g. "24h,1h") after a popup opened, to
        // check that an open menu updates in place, and how fast.
        let periods: Vec<Period> = seq
            .split(',')
            .filter_map(|v| PERIODS.into_iter().find(|p| p.as_str() == v.trim()))
            .collect();
        let proxy = event_loop.create_proxy();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(3500));
            for p in periods {
                let _ = proxy.send_event(UserEvent::SetPeriod(p));
                std::thread::sleep(std::time::Duration::from_millis(800));
            }
        });
    }
    {
        // Warm WebKit up once the menu bar item is in place.
        let proxy = event_loop.create_proxy();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(1000));
            let _ = proxy.send_event(UserEvent::Warm);
        });
    }
    if let Ok(which) = std::env::var("LCM_POPUP") {
        // e.g. LCM_POPUP=menu or LCM_POPUP=0 (first environment's submenu)
        let proxy = event_loop.create_proxy();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(1500));
            let _ = proxy.send_event(match which.as_str() {
                "settings" | "logs" | "deploylog" | "commands" | "vars" | "update" => {
                    UserEvent::DebugWindow(which)
                }
                _ => UserEvent::DebugPopup(which.parse().ok()),
            });
        });
    }

    event_loop.run(move |event, target, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::NewEvents(StartCause::Init) => {
                install_edit_menu();
                #[cfg(target_os = "macos")]
                {
                    let proxy = app.proxy.clone();
                    menu_views::set_range_handler(move |kind, i| {
                        let _ = proxy.send_event(match kind {
                            menu_views::Segment::Range => match PERIODS.get(i) {
                                Some(p) => UserEvent::SetPeriod(*p),
                                None => return,
                            },
                            menu_views::Segment::Org => UserEvent::SetOrg(i),
                        });
                    });
                }
                #[cfg(target_os = "macos")]
                if let Ok(a) = std::env::var("LCM_APPEARANCE") {
                    menu_views::force_appearance(a == "dark");
                }
                app.tray = Some(
                    TrayIconBuilder::new()
                        .with_title("")
                        .with_tooltip("Laravel Cloud")
                        .build()
                        .expect("tray icon"),
                );
                app.rerender();
                if !demo && app.tokens.read().unwrap().is_empty() {
                    app.open(WinKey::Settings, target);
                }
            }
            Event::UserEvent(UserEvent::Snapshot(s)) => {
                app.snapshot = s;
                app.snapshot.hidden = app.settings().hidden_in(&app.snapshot.apps);
                app.loading = false;
                app.sync_account_names();
                app.rerender();
            }
            Event::UserEvent(UserEvent::Menu(e)) => {
                if let Some(action) = app.actions.get(e.id()).cloned() {
                    if let Action::Quit = action {
                        *control_flow = ControlFlow::Exit;
                    } else {
                        app.handle(action, target);
                    }
                }
            }
            Event::UserEvent(UserEvent::Ipc { key, msg }) => app.on_ipc(key, &msg, target),
            Event::UserEvent(UserEvent::SetPeriod(p)) => app.set_period(p),
            Event::UserEvent(UserEvent::SetOrg(i)) => app.set_org(i),
            Event::UserEvent(UserEvent::UpdateChecked { result, manual }) => {
                app.on_update_checked(result, manual)
            }
            Event::UserEvent(UserEvent::UpdateInstalled(bundle)) => {
                updater::relaunch(&bundle);
                *control_flow = ControlFlow::Exit;
            }
            Event::UserEvent(UserEvent::UpdateFailed(e)) => {
                app.installing = false;
                app.rerender();
                menu_views::alert("Update failed", &e);
            }
            Event::UserEvent(UserEvent::ToWindow { key, func, arg }) => {
                if let Some(w) = app.windows.get(&key) {
                    w.call(func, &arg);
                }
            }
            Event::UserEvent(UserEvent::AccountAdded { id, name, token }) => {
                app.tokens.write().unwrap().insert(id.clone(), token);
                {
                    let mut s = app.settings.write().unwrap();
                    s.accounts.push(Account {
                        id,
                        name: name.clone(),
                    });
                    let _ = settings::save(&s);
                }
                app.push_credentials();
                app.loading = true;
                app.rerender();
                app.refresh_settings_accounts(Some(&format!("Connected {name}")));
            }
            Event::UserEvent(UserEvent::DebugPopup(row)) => {
                #[cfg(target_os = "macos")]
                if let Some(menu) = &app.menu {
                    let path: Vec<usize> = match row {
                        Some(i) => app.row_paths.get(i).map(|p| vec![*p]).unwrap_or_default(),
                        None => vec![],
                    };
                    menu_views::popup(menu.ns_menu(), &path, 1200.0, 1000.0);
                }
                let _ = row;
            }
            Event::UserEvent(UserEvent::Warm) => {
                if app.warm.is_none() {
                    app.warm = windows::WebWindow::warm(target).ok();
                }
            }
            Event::UserEvent(UserEvent::OpenWindow(key)) => app.open(key, target),
            Event::UserEvent(UserEvent::ShowWindow(key)) => {
                if let Some(w) = app.windows.get(&key) {
                    w.show();
                }
            }
            Event::UserEvent(UserEvent::DebugWindow(kind)) => {
                let env = app
                    .snapshot
                    .all_environments()
                    .next()
                    .map(|(_, e)| e.id.clone())
                    .unwrap_or_default();
                let key = match kind.as_str() {
                    "update" => {
                        // A sample release built from this version's changelog.
                        let notes = changelog::releases()
                            .into_iter()
                            .next()
                            .map(|r| {
                                r.groups
                                    .iter()
                                    .map(|(g, items)| {
                                        format!("### {g}\n\n- {}\n", items.join("\n- "))
                                    })
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            })
                            .unwrap_or_default();
                        app.update = Some(updater::Release {
                            version: "9.9.9".into(),
                            notes,
                            page: "https://github.com/mstaack/lc-menubar/releases".into(),
                            zip_url: None,
                            sha256_url: None,
                        });
                        WinKey::Update
                    }
                    "logs" => WinKey::Logs(env),
                    "deploylog" => WinKey::DeployLog(env),
                    "commands" => WinKey::Commands(env),
                    "vars" => WinKey::Vars(env),
                    _ => WinKey::Settings,
                };
                app.open(key, target);
            }
            Event::WindowEvent {
                window_id,
                event: WindowEvent::CloseRequested,
                ..
            } => {
                app.close_window(window_id, target);
            }
            _ => {}
        }
    });
}

/// Tokens for all saved accounts, migrating a single-token setup on first run.
fn load_tokens(s: &mut Settings) -> HashMap<String, String> {
    let mut tokens = HashMap::new();
    if s.accounts.is_empty() {
        let id = new_account_id();
        if let Some(t) = system::migrate_legacy_token(&id) {
            s.accounts.push(Account {
                id: id.clone(),
                name: "Laravel Cloud".into(),
            });
            let _ = settings::save(s);
            tokens.insert(id, t);
        }
    }
    for a in &s.accounts {
        if let Some(t) = system::load_token(&a.id) {
            tokens.insert(a.id.clone(), t);
        }
    }
    if let Some(t) = system::env_token() {
        tokens.insert(ENV_ACCOUNT.into(), t);
    }
    tokens
}

fn credentials(settings: &Shared, tokens: &Arc<RwLock<HashMap<String, String>>>) -> Credentials {
    let tokens = tokens.read().unwrap();
    let s = settings.read().unwrap();
    let mut out: Credentials = s
        .accounts
        .iter()
        .filter_map(|a| tokens.get(&a.id).map(|t| (a.id.clone(), t.clone())))
        .collect();
    if let Some(t) = tokens.get(ENV_ACCOUNT) {
        out.push((ENV_ACCOUNT.into(), t.clone()));
    }
    out
}

fn new_account_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    format!("{nanos:x}")
}

impl App {
    fn settings(&self) -> Settings {
        self.settings.read().unwrap().clone()
    }

    fn push_credentials(&self) {
        let _ = self.poller.send(Command::SetAccounts(credentials(
            &self.settings,
            &self.tokens,
        )));
    }

    /// Keep saved account names in step with the organization names the API reports.
    fn sync_account_names(&mut self) {
        let mut changed = false;
        {
            let mut s = self.settings.write().unwrap();
            for app in &self.snapshot.apps {
                if let Some(a) = s.accounts.iter_mut().find(|a| a.id == app.account)
                    && a.name != app.org
                    && !app.org.is_empty()
                {
                    a.name = app.org.clone();
                    changed = true;
                }
            }
            if changed {
                let _ = settings::save(&s);
            }
        }
        if changed {
            self.refresh_settings_accounts(None);
        }
    }

    fn rerender(&mut self) {
        let started = std::time::Instant::now();
        self.rerender_inner();
        if std::env::var_os("LCM_TIMING").is_some() {
            eprintln!(
                "rerender: {:.1} ms",
                started.elapsed().as_secs_f64() * 1000.0
            );
        }
    }

    fn rerender_inner(&mut self) {
        let settings = self.settings();
        let Some(tray) = &self.tray else { return };
        #[cfg(target_os = "macos")]
        charts::set_dark(menu_views::is_dark());
        let t0 = std::time::Instant::now();
        let update = self
            .update
            .as_ref()
            .map(|r| (r.version.as_str(), self.installing));
        let built = build_menu(&self.snapshot, &settings, self.loading, update);
        if std::env::var_os("LCM_TIMING").is_some() {
            eprintln!(
                "  build_menu (incl. chart rendering): {:.1} ms",
                t0.elapsed().as_secs_f64() * 1000.0
            );
        }
        let layout: Vec<String> = built
            .cards
            .iter()
            .map(|(p, _)| format!("{p:?}"))
            .chain(built.rows.iter().map(|(p, _)| format!("{p:?}")))
            .chain(built.signature.iter().cloned())
            .collect();
        // Swapping the menu would leave an open menu showing stale content. When the
        // structure is unchanged, update the current menu's cards and rows in place.
        #[cfg(target_os = "macos")]
        if let Some(current) = &self.menu
            && layout == self.layout
        {
            let t1 = std::time::Instant::now();
            menu_views::apply(current.ns_menu(), &built.cards, &built.rows, &built.hidden);
            if std::env::var_os("LCM_TIMING").is_some() {
                eprintln!(
                    "  in-place apply: {:.1} ms",
                    t1.elapsed().as_secs_f64() * 1000.0
                );
            }
            self.org_ids = built.org_ids;
            let view = active_view(&self.snapshot, &settings);
            let _ = tray.set_tooltip(Some(summary(&view, settings.failed_jobs_red)));
            tray.set_title(menu_title(&view, &settings));
            set_status_icon(tray, view.light(settings.failed_jobs_red));
            return;
        }
        let t1 = std::time::Instant::now();
        built.attach_cards();
        if std::env::var_os("LCM_TIMING").is_some() {
            eprintln!(
                "  attach views: {:.1} ms",
                t1.elapsed().as_secs_f64() * 1000.0
            );
        }
        self.row_paths = built.rows.iter().map(|(p, _)| p[0]).collect();
        self.layout = layout;
        let Built {
            menu,
            actions,
            org_ids,
            ..
        } = built;
        self.org_ids = org_ids;
        self.actions = actions;
        self.menu = Some(menu.clone());
        tray.set_menu(Some(Box::new(menu)));
        let view = active_view(&self.snapshot, &settings);
        let _ = tray.set_tooltip(Some(summary(&view, settings.failed_jobs_red)));
        tray.set_title(menu_title(&view, &settings));
        // After the title: the dot is placed relative to where the image is drawn.
        set_status_icon(tray, view.light(settings.failed_jobs_red));
    }

    fn set_org(&mut self, i: usize) {
        let Some(id) = self.org_ids.get(i).cloned() else {
            return;
        };
        {
            let mut s = self.settings.write().unwrap();
            if s.active_account == id {
                return;
            }
            s.active_account = id;
            let _ = settings::save(&s);
        }
        // Purely local: no network, the menu updates in place.
        self.rerender();
    }

    fn set_period(&mut self, p: Period) {
        {
            let mut s = self.settings.write().unwrap();
            if s.metrics_period == p {
                return;
            }
            s.metrics_period = p;
            let _ = settings::save(&s);
        }
        if self.demo {
            self.snapshot = demo_snapshot(p);
            self.snapshot.hidden = self.settings().hidden_in(&self.snapshot.apps);
        } else {
            let _ = self.poller.send(Command::SettingsChanged);
        }
        self.rerender();
    }

    fn handle(&mut self, action: Action, target: &EventLoopWindowTarget<UserEvent>) {
        match action {
            Action::Refresh => {
                let _ = self.poller.send(Command::Refresh { topology: true });
            }
            Action::OpenUrl(u) => system::open_url(&u),
            Action::Copy(t) => menu_views::copy_text(&t),
            Action::ShowText { title, text } => menu_views::alert(&title, &text),
            Action::Env { env_id, action } => self.env_action(env_id, action),
            Action::Window(key) => self.open(key, target),
            Action::Update => self.install_update(),
            Action::About => {
                if menu_views::ask(
                    &format!("LC Menubar {}", env!("CARGO_PKG_VERSION")),
                    ABOUT_TEXT,
                    "Open GitHub",
                    "Close",
                ) {
                    system::open_url(AUTHOR_URL);
                }
            }
            Action::Quit => {}
        }
    }

    fn env_label(&self, env_id: &str) -> String {
        self.snapshot
            .all_environments()
            .find(|(_, e)| e.id == env_id)
            .map(|(a, e)| format!("{} · {}", a.name, e.name))
            .unwrap_or_else(|| "environment".into())
    }

    fn client_for(&self, env_id: &str) -> Result<api::Client, String> {
        let account = self
            .snapshot
            .all_environments()
            .find(|(_, e)| e.id == env_id)
            .map(|(a, _)| a.account.clone())
            .ok_or("Unknown environment, refresh and try again")?;
        let token = self
            .tokens
            .read()
            .unwrap()
            .get(&account)
            .cloned()
            .ok_or("No token for this organization")?;
        api::Client::new(token).map_err(|e| e.to_string())
    }

    /// Confirm with a native dialog, then run the API call as a background job.
    /// Checks GitHub for a newer release now and every six hours while enabled.
    fn schedule_update_checks(&self) {
        let proxy = self.proxy.clone();
        let settings = self.settings.clone();
        self.jobs.spawn(async move {
            // Let startup settle before the first network call.
            tokio::time::sleep(std::time::Duration::from_secs(20)).await;
            loop {
                if settings.read().unwrap().check_updates {
                    let result = updater::check().await.map_err(|e| format!("{e:#}"));
                    let _ = proxy.send_event(UserEvent::UpdateChecked {
                        result,
                        manual: false,
                    });
                }
                tokio::time::sleep(std::time::Duration::from_secs(6 * 3600)).await;
            }
        });
    }

    fn check_updates_now(&self) {
        let proxy = self.proxy.clone();
        self.jobs.spawn(async move {
            let result = updater::check().await.map_err(|e| format!("{e:#}"));
            let _ = proxy.send_event(UserEvent::UpdateChecked {
                result,
                manual: true,
            });
        });
    }

    fn on_update_checked(
        &mut self,
        result: Result<Option<updater::Release>, String>,
        manual: bool,
    ) {
        match result {
            Ok(found) => {
                if manual && found.is_none() {
                    self.settings_toast(
                        &format!("LC Menubar {} is up to date", updater::CURRENT),
                        false,
                    );
                }
                if found != self.update {
                    self.update = found.clone();
                    self.rerender();
                }
                // Checked from Settings: offer the install right away.
                if manual && let Some(r) = found {
                    self.settings_toast(&format!("LC Menubar {} is available", r.version), false);
                    self.install_update();
                }
            }
            Err(e) => {
                if manual {
                    self.settings_toast(&format!("Update check failed: {e}"), true);
                } else {
                    eprintln!("update check failed: {e}");
                }
            }
        }
    }

    /// Offer the update in its own window (notes, Later, Install and restart).
    fn install_update(&mut self) {
        if self.update.is_some() {
            let _ = self.proxy.send_event(UserEvent::OpenWindow(WinKey::Update));
        }
    }

    fn on_update_window(&mut self, kind: &str, target: &EventLoopWindowTarget<UserEvent>) {
        let Some(release) = self.update.clone() else {
            return self.close_key(&WinKey::Update, target);
        };
        match kind {
            "page" => system::open_url(&release.page),
            "install" => {
                self.close_key(&WinKey::Update, target);
                if !updater::can_install() || release.zip_url.is_none() {
                    // Not in a writable bundle (development build, or no
                    // permission): the release page has the download.
                    system::open_url(&release.page);
                } else {
                    self.start_install(release);
                }
            }
            _ => {}
        }
    }

    fn start_install(&mut self, release: updater::Release) {
        self.installing = true;
        self.rerender();
        let proxy = self.proxy.clone();
        self.jobs.spawn(async move {
            let event = match updater::install(&release).await {
                Ok(bundle) => UserEvent::UpdateInstalled(bundle),
                Err(e) => UserEvent::UpdateFailed(format!("{e:#}")),
            };
            let _ = proxy.send_event(event);
        });
    }

    fn env_action(&self, env_id: String, action: EnvAction) {
        let label = self.env_label(&env_id);
        // Switching asks for the branch first (when not picked from the menu).
        let action = match action {
            EnvAction::SwitchBranch(None) => {
                let Some(branch) = menu_views::prompt(
                    "Switch branch",
                    &format!("Which branch should {label} deploy?"),
                    "branch name",
                    "Continue",
                ) else {
                    return;
                };
                EnvAction::SwitchBranch(Some(branch))
            }
            other => other,
        };
        let from = self
            .snapshot
            .all_environments()
            .find(|(_, e)| e.id == env_id)
            .and_then(|(_, e)| e.latest.as_ref())
            .map(|d| d.branch.clone())
            .unwrap_or_default();
        let (title, question, button, done) = match &action {
            EnvAction::SwitchBranch(branch) => {
                let branch = branch.clone().unwrap_or_default();
                (
                    "Switch branch",
                    if from.is_empty() {
                        format!("Switch {label} to {branch} and deploy it?")
                    } else {
                        format!("Switch {label} from {from} to {branch} and deploy it?")
                    },
                    "Switch and deploy",
                    "Deployment started",
                )
            }
            EnvAction::Deploy => {
                let current = self
                    .snapshot
                    .all_environments()
                    .find(|(_, e)| e.id == env_id)
                    .and_then(|(_, e)| e.latest.as_ref())
                    .map(|d| {
                        format!(
                            "\n\nCurrently deployed: {} {}",
                            d.short_hash(),
                            first_line(&d.commit_message)
                        )
                    })
                    .unwrap_or_default();
                (
                    "Deploy",
                    format!("Start a new deployment of {label}?{current}"),
                    "Deploy",
                    "Deployment started",
                )
            }
            EnvAction::Start => (
                "Start environment",
                format!("Start {label}? This also triggers a deployment."),
                "Start",
                "Environment starting",
            ),
            EnvAction::Stop => (
                "Stop environment",
                format!(
                    "Stop {label}? It stops serving traffic and cancels any running deployment."
                ),
                "Stop",
                "Environment stopping",
            ),
            EnvAction::Purge => (
                "Purge edge cache",
                format!("Purge everything cached at the edge for {label}?"),
                "Purge",
                "Edge cache purged",
            ),
            EnvAction::RetryJob { name, .. } => (
                "Retry failed job",
                format!("Put the failed job {name} of {label} back on its queue?"),
                "Retry",
                "Job queued again",
            ),
            EnvAction::DeleteJob { name, .. } => (
                "Delete failed job",
                format!("Delete the failed job {name} of {label}? It will not run again."),
                "Delete",
                "Failed job deleted",
            ),
            EnvAction::DeleteAllJobs { count, .. } => (
                "Delete all failed jobs",
                format!(
                    "Delete all {count} failed job{} of {label}? They will not run again.",
                    if *count == 1 { "" } else { "s" }
                ),
                "Delete all",
                "Failed jobs are being deleted",
            ),
        };
        if !menu_views::confirm(title, &question, button) {
            return;
        }
        let client = match self.client_for(&env_id) {
            Ok(c) => c,
            Err(e) => return menu_views::alert("LC Menubar", &e),
        };
        let poller = self.poller.clone();
        self.jobs.spawn(async move {
            let result = match action {
                EnvAction::Deploy => client.deploy(&env_id).await,
                EnvAction::SwitchBranch(branch) => {
                    let branch = branch.unwrap_or_default();
                    match client.set_branch(&env_id, &branch).await {
                        Ok(()) => client
                            .deploy(&env_id)
                            .await
                            .map(|m| format!("Switched to {branch}. {m}")),
                        Err(e) => Err(e),
                    }
                }
                EnvAction::Start => client
                    .start_environment(&env_id)
                    .await
                    .map(|_| done.to_string()),
                EnvAction::Stop => client
                    .stop_environment(&env_id)
                    .await
                    .map(|_| done.to_string()),
                EnvAction::Purge => client
                    .purge_edge_cache(&env_id)
                    .await
                    .map(|_| done.to_string()),
                EnvAction::RetryJob {
                    instance_id,
                    job_id,
                    ..
                } => client
                    .retry_failed_job(&instance_id, &job_id)
                    .await
                    .map(|_| done.to_string()),
                EnvAction::DeleteJob {
                    instance_id,
                    job_id,
                    ..
                } => client
                    .delete_failed_job(&instance_id, &job_id)
                    .await
                    .map(|_| done.to_string()),
                EnvAction::DeleteAllJobs { instance_ids, .. } => {
                    let before = Utc::now();
                    let mut result = Ok(done.to_string());
                    for id in &instance_ids {
                        if let Err(e) = client.delete_failed_jobs_before(id, before).await {
                            result = Err(e);
                            break;
                        }
                    }
                    result
                }
            };
            let (t, b) = match result {
                Ok(msg) => (label.clone(), msg),
                Err(e) => (format!("{title} failed: {label}"), format!("{e:#}")),
            };
            tokio::task::spawn_blocking(move || system::notify(&t, &b));
            let _ = poller.send(Command::Refresh { topology: true });
        });
    }

    // ------------------------------------------------------------ windows

    fn update_activation(&self, target: &EventLoopWindowTarget<UserEvent>) {
        #[cfg(target_os = "macos")]
        {
            use tao::platform::macos::{ActivationPolicy, EventLoopWindowTargetExtMacOS};
            let any = !self.windows.is_empty();
            target.set_activation_policy_at_runtime(if any {
                ActivationPolicy::Regular
            } else {
                ActivationPolicy::Accessory
            });
            if any {
                target.show_application();
            }
        }
    }

    fn close_window(&mut self, id: WindowId, target: &EventLoopWindowTarget<UserEvent>) {
        self.windows.retain(|_, w| w.id() != id);
        self.update_activation(target);
    }

    fn close_key(&mut self, key: &WinKey, target: &EventLoopWindowTarget<UserEvent>) {
        if let Some(id) = self.windows.get(key).map(WebWindow::id) {
            self.close_window(id, target);
        }
    }

    fn open(&mut self, key: WinKey, target: &EventLoopWindowTarget<UserEvent>) {
        if let Some(w) = self.windows.get(&key) {
            w.show();
            return;
        }
        let (title, size, html) = match &key {
            WinKey::Settings => {
                let init = self.settings_init();
                (
                    "LC Menubar Settings".to_string(),
                    (820.0, 600.0),
                    windows::settings_html(&init),
                )
            }
            WinKey::Vars(env) => {
                let label = self.env_label(env);
                (
                    format!("{label} — Environment variables"),
                    (760.0, 620.0),
                    windows::vars_html(&json!({ "title": label })),
                )
            }
            WinKey::Logs(env) => {
                let label = self.env_label(env);
                (
                    format!("{label} — Logs"),
                    (980.0, 680.0),
                    windows::logs_html(&json!({ "title": label })),
                )
            }
            WinKey::DeployLog(env) => {
                let label = self.env_label(env);
                (
                    format!("{label} — Deployment log"),
                    (860.0, 680.0),
                    windows::deploy_log_html(&json!({ "title": label })),
                )
            }
            WinKey::Update => {
                let Some(release) = self.update.clone() else {
                    return;
                };
                let icon = charts::app_icon_png(128)
                    .map(|png| format!("data:image/png;base64,{}", windows::base64(&png)))
                    .unwrap_or_default();
                (
                    "Software Update".to_string(),
                    (560.0, 520.0),
                    windows::update_html(&json!({
                        "version": release.version,
                        "current": updater::CURRENT,
                        "groups": changelog::note_groups(&release.notes),
                        "canInstall": updater::can_install() && release.zip_url.is_some(),
                        "icon": icon,
                    })),
                )
            }
            WinKey::Commands(env) => {
                let label = self.env_label(env);
                let favorites = self.settings().favorite_commands;
                (
                    format!("{label} — Commands"),
                    (860.0, 640.0),
                    windows::commands_html(&json!({ "title": label, "favorites": favorites })),
                )
            }
        };
        let proxy = self.proxy.clone();
        let ipc_key = key.clone();
        let t_open = std::time::Instant::now();
        self.window_opened_at = Some(t_open);
        match WebWindow::open(target, &title, size, html, move |msg| {
            let _ = proxy.send_event(UserEvent::Ipc {
                key: ipc_key.clone(),
                msg,
            });
        }) {
            Ok(w) => {
                if std::env::var_os("LCM_TIMING").is_some() {
                    eprintln!(
                        "window {key:?}: created in {:.1} ms",
                        t_open.elapsed().as_secs_f64() * 1000.0
                    );
                }
                self.windows.insert(key.clone(), w);
                // Fallback in case the page never reports `ready`.
                let proxy = self.proxy.clone();
                let show_key = key.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(1500));
                    let _ = proxy.send_event(UserEvent::ShowWindow(show_key));
                });
                match &key {
                    WinKey::Vars(env) => self.load_vars(env),
                    WinKey::Commands(env) => self.load_history(env),
                    WinKey::DeployLog(env) => self.load_deploy_log(env),
                    _ => {}
                }
            }
            Err(e) => menu_views::alert("Could not open window", &e.to_string()),
        }
        self.update_activation(target);
    }

    fn to_window(&self, key: WinKey, func: &'static str, arg: Value) {
        let _ = self
            .proxy
            .send_event(UserEvent::ToWindow { key, func, arg });
    }

    fn settings_init(&self) -> Value {
        let s = self.settings();
        let tokens = self.tokens.read().unwrap();
        let envs: Vec<Value> = self
            .snapshot
            .all_environments()
            .map(|(a, e)| json!({ "id": e.id, "appId": a.id, "app": a.name, "org": a.org, "name": e.name }))
            .collect();
        json!({
            "settings": s,
            "accounts": s.accounts.iter().map(|a| json!({
                "id": a.id, "name": a.name, "connected": tokens.contains_key(&a.id)
            })).collect::<Vec<_>>(),
            "envAccount": tokens.contains_key(ENV_ACCOUNT),
            "envs": envs,
            "version": env!("CARGO_PKG_VERSION"),
            "changelog": changelog::releases(),
            // Development: open Settings on a tab (e.g. LCM_TAB=news), for screenshots.
            "tab": std::env::var("LCM_TAB").ok(),
        })
    }

    fn refresh_settings_accounts(&self, toast: Option<&str>) {
        if let Some(w) = self.windows.get(&WinKey::Settings) {
            w.call("setInit", &self.settings_init());
            if let Some(t) = toast {
                w.toast(t, false);
            }
        }
    }

    fn on_ipc(&mut self, key: WinKey, msg: &str, target: &EventLoopWindowTarget<UserEvent>) {
        let msg: Value = match serde_json::from_str(msg) {
            Ok(v) => v,
            Err(e) => return eprintln!("bad ipc message: {e}"),
        };
        let kind = msg
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if kind == "close" {
            return self.close_key(&key, target);
        }
        if kind == "ready" {
            if let Some(w) = self.windows.get(&key) {
                w.show();
            }
            if let (Some(t), true) = (
                self.window_opened_at.take(),
                std::env::var_os("LCM_TIMING").is_some(),
            ) {
                eprintln!(
                    "window {key:?}: page ready after {:.1} ms",
                    t.elapsed().as_secs_f64() * 1000.0
                );
            }
            return;
        }
        match key.clone() {
            WinKey::Settings => self.on_settings(&kind, msg),
            WinKey::Vars(env) => self.on_vars(&env, &kind, msg),
            WinKey::Logs(env) => self.on_logs(&env, &kind, msg),
            WinKey::DeployLog(env) => match kind.as_str() {
                "fetch" => self.load_deploy_log(&env),
                "copy" => menu_views::copy_text(msg["text"].as_str().unwrap_or_default()),
                _ => {}
            },
            WinKey::Commands(env) => self.on_commands(&env, &kind, msg),
            WinKey::Update => self.on_update_window(&kind, target),
        }
    }

    fn settings_toast(&self, text: &str, error: bool) {
        if let Some(w) = self.windows.get(&WinKey::Settings) {
            w.toast(text, error);
        }
    }

    fn on_settings(&mut self, kind: &str, msg: Value) {
        match kind {
            "open_author" => system::open_url(AUTHOR_URL),
            "check_updates" => {
                if self.demo {
                    return self.settings_toast("Update checks are off in demo mode", false);
                }
                self.settings_toast("Checking for updates…", false);
                self.check_updates_now();
            }
            "save" => {
                let Ok(mut new) = serde_json::from_value::<Settings>(msg["settings"].clone())
                else {
                    return self.settings_toast("Could not read settings", true);
                };
                let old = self.settings();
                // Accounts are managed separately; never trust the page's copy.
                new.accounts = old.accounts.clone();
                let new = new.sanitized();
                if new.start_at_login != old.start_at_login
                    && let Err(e) = settings::apply_login_item(new.start_at_login)
                {
                    self.settings_toast(&format!("Start at login: {e}"), true);
                    return self.refresh_settings_accounts(None);
                }
                *self.settings.write().unwrap() = new.clone();
                match settings::save(&new) {
                    Ok(()) => self.settings_toast("Saved", false),
                    Err(e) => self.settings_toast(&format!("Could not save settings: {e}"), true),
                }
                // Apply hidden projects and environments at once, before the next poll.
                self.snapshot.hidden = new.hidden_in(&self.snapshot.apps);
                let _ = self.poller.send(Command::SettingsChanged);
                self.rerender();
            }
            "addAccount" => {
                let token = msg["token"].as_str().unwrap_or_default().trim().to_string();
                if token.is_empty() {
                    return self.settings_toast("Paste a token first", true);
                }
                let proxy = self.proxy.clone();
                self.settings_toast("Checking token…", false);
                self.jobs.spawn(async move {
                    let result = match api::Client::new(token.clone()) {
                        Ok(c) => c.organization().await,
                        Err(e) => Err(e),
                    };
                    match result {
                        Ok(name) => {
                            let id = new_account_id();
                            if let Err(e) = system::save_token(&id, &token) {
                                let _ = proxy.send_event(UserEvent::ToWindow {
                                    key: WinKey::Settings,
                                    func: "toast",
                                    arg: json!({ "text": format!("Keychain: {e}"), "error": true }),
                                });
                                return;
                            }
                            let _ = proxy.send_event(UserEvent::AccountAdded { id, name, token });
                        }
                        Err(e) => {
                            let _ = proxy.send_event(UserEvent::ToWindow {
                                key: WinKey::Settings,
                                func: "toast",
                                arg: json!({ "text": format!("Token rejected: {e:#}"), "error": true }),
                            });
                        }
                    }
                });
            }
            "removeAccount" => {
                let id = msg["id"].as_str().unwrap_or_default().to_string();
                let name = self
                    .settings()
                    .accounts
                    .iter()
                    .find(|a| a.id == id)
                    .map(|a| a.name.clone())
                    .unwrap_or_else(|| "this organization".into());
                if !menu_views::confirm(
                    &format!("Remove {name}?"),
                    "Its API token is deleted from the Keychain and its projects leave the menu. You can connect it again with a new token.",
                    "Remove",
                ) {
                    return;
                }
                if let Err(e) = system::delete_token(&id) {
                    return self.settings_toast(&format!("Keychain: {e}"), true);
                }
                self.tokens.write().unwrap().remove(&id);
                {
                    let mut s = self.settings.write().unwrap();
                    s.accounts.retain(|a| a.id != id);
                    let _ = settings::save(&s);
                }
                self.push_credentials();
                self.snapshot.apps.retain(|a| a.account != id);
                self.rerender();
                self.refresh_settings_accounts(Some("Organization removed"));
            }
            _ => {}
        }
    }

    // ---------------------------------------------------- environment variables

    fn load_vars(&self, env_id: &str) {
        let key = WinKey::Vars(env_id.to_string());
        let (proxy, env_id, client) = (
            self.proxy.clone(),
            env_id.to_string(),
            self.client_for(env_id),
        );
        self.jobs.spawn(async move {
            let (func, arg) = match client {
                Ok(c) => match c.variables(&env_id).await {
                    Ok(vars) => ("loaded", json!({ "vars": vars })),
                    Err(e) => ("failed", json!({ "text": format!("{e:#}") })),
                },
                Err(e) => ("failed", json!({ "text": e })),
            };
            let _ = proxy.send_event(UserEvent::ToWindow { key, func, arg });
        });
    }

    fn on_vars(&mut self, env_id: &str, kind: &str, msg: Value) {
        let key = WinKey::Vars(env_id.to_string());
        match kind {
            "reload" => self.load_vars(env_id),
            "save" => {
                // A payload that does not parse must never turn into "delete everything".
                let parse = |v: &Value| serde_json::from_value::<Vec<(String, String)>>(v.clone());
                let (Ok(original), Ok(edited)) = (parse(&msg["original"]), parse(&msg["edited"]))
                else {
                    return self.to_window(
                        key,
                        "failed",
                        json!({ "text": "Could not read the edited variables" }),
                    );
                };
                let changes = match vars::diff(&original, &edited) {
                    Ok(c) => c,
                    Err(e) => return self.to_window(key, "failed", json!({ "text": e })),
                };
                if changes.is_empty() {
                    return self.to_window(key, "saved", json!({ "text": "No changes" }));
                }
                let mut detail = vec![];
                if !changes.upserts.is_empty() {
                    let keys: Vec<&str> = changes.upserts.iter().map(|(k, _)| k.as_str()).collect();
                    detail.push(format!("Set: {}", keys.join(", ")));
                }
                if !changes.deletes.is_empty() {
                    detail.push(format!("Delete: {}", changes.deletes.join(", ")));
                }
                if !menu_views::confirm(
                    &format!("Save {} to {}?", changes.summary(), self.env_label(env_id)),
                    &model::truncate(&detail.join("\n\n"), 900),
                    "Save",
                ) {
                    return self.to_window(key, "failed", json!({ "text": "Not saved" }));
                }
                let (proxy, env, client) = (
                    self.proxy.clone(),
                    env_id.to_string(),
                    self.client_for(env_id),
                );
                let reload_key = key.clone();
                self.jobs.spawn(async move {
                    let result: Result<String, String> = async {
                        let c = client?;
                        c.set_variables(&env, &changes.upserts)
                            .await
                            .map_err(|e| format!("{e:#}"))?;
                        c.delete_variables(&env, &changes.deletes)
                            .await
                            .map_err(|e| format!("{e:#}"))?;
                        Ok(format!("{}. Deploy to apply", changes.summary()))
                    }
                    .await;
                    let (func, arg) = match &result {
                        Ok(t) => ("saved", json!({ "text": t })),
                        Err(e) => ("failed", json!({ "text": e })),
                    };
                    let _ = proxy.send_event(UserEvent::ToWindow { key, func, arg });
                    if result.is_ok() {
                        let _ = proxy.send_event(UserEvent::Ipc {
                            key: reload_key,
                            msg: r#"{"type":"reload"}"#.into(),
                        });
                    }
                });
            }
            "deploy" => self.env_action(env_id.to_string(), EnvAction::Deploy),
            _ => {}
        }
    }

    // ------------------------------------------------------------------- logs

    fn on_logs(&mut self, env_id: &str, kind: &str, msg: Value) {
        if kind != "fetch" {
            return;
        }
        let key = WinKey::Logs(env_id.to_string());
        let mode = msg["mode"].as_str().unwrap_or("replace").to_string();
        let query: api::LogQuery = match serde_json::from_value(msg["query"].clone()) {
            Ok(q) => q,
            Err(e) => return self.to_window(key, "logsFailed", json!({ "text": e.to_string() })),
        };
        let (proxy, env, client) = (
            self.proxy.clone(),
            env_id.to_string(),
            self.client_for(env_id),
        );
        self.jobs.spawn(async move {
            let (func, arg) = match client {
                Ok(c) => match c.logs(&env, &query).await {
                    Ok(v) => (
                        "logsLoaded",
                        json!({ "mode": mode, "data": v["data"], "meta": v["meta"] }),
                    ),
                    Err(e) => ("logsFailed", json!({ "text": format!("{e:#}") })),
                },
                Err(e) => ("logsFailed", json!({ "text": e })),
            };
            let _ = proxy.send_event(UserEvent::ToWindow { key, func, arg });
        });
    }

    /// Fetch the latest deployment's log of `env_id` into its window.
    fn load_deploy_log(&self, env_id: &str) {
        let key = WinKey::DeployLog(env_id.to_string());
        let Some(d) = self
            .snapshot
            .all_environments()
            .find(|(_, e)| e.id == env_id)
            .and_then(|(_, e)| e.latest.clone())
        else {
            return self.to_window(key, "logFailed", json!({ "text": "No deployment yet" }));
        };
        let head = json!({
            "hash": d.short_hash(),
            "branch": d.branch,
            "message": d.commit_message,
            "phase": format!("{:?}", d.phase()),
        });
        if self.demo {
            let arg = json!({ "deployment": head, "log": demo_deploy_log() });
            return self.to_window(key, "logLoaded", arg);
        }
        let (proxy, client) = (self.proxy.clone(), self.client_for(env_id));
        self.jobs.spawn(async move {
            let (func, arg) = match client {
                Ok(c) => match c.deployment_log(&d.id).await {
                    Ok(log) => ("logLoaded", json!({ "deployment": head, "log": log })),
                    Err(e) => ("logFailed", json!({ "text": format!("{e:#}") })),
                },
                Err(e) => ("logFailed", json!({ "text": e })),
            };
            let _ = proxy.send_event(UserEvent::ToWindow { key, func, arg });
        });
    }

    // --------------------------------------------------------------- commands

    fn load_history(&self, env_id: &str) {
        let key = WinKey::Commands(env_id.to_string());
        let (proxy, env, client) = (
            self.proxy.clone(),
            env_id.to_string(),
            self.client_for(env_id),
        );
        self.jobs.spawn(async move {
            let arg = match client {
                Ok(c) => match c.commands(&env).await {
                    Ok(v) => json!({ "items": v["data"] }),
                    Err(e) => json!({ "error": format!("{e:#}") }),
                },
                Err(e) => json!({ "error": e }),
            };
            let _ = proxy.send_event(UserEvent::ToWindow {
                key,
                func: "historyLoaded",
                arg,
            });
        });
    }

    fn on_commands(&mut self, env_id: &str, kind: &str, msg: Value) {
        let key = WinKey::Commands(env_id.to_string());
        match kind {
            "history" => self.load_history(env_id),
            "favorites" => {
                let favs: Vec<String> =
                    serde_json::from_value(msg["favorites"].clone()).unwrap_or_default();
                let mut s = self.settings.write().unwrap();
                s.favorite_commands = favs;
                let _ = settings::save(&s);
            }
            "run" => {
                let command = msg["command"]
                    .as_str()
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                if command.is_empty() {
                    return;
                }
                let label = self.env_label(env_id);
                let client = match self.client_for(env_id) {
                    Ok(c) => c,
                    Err(e) => return self.to_window(key, "commandFailed", json!({ "text": e })),
                };
                let question = format!("Run this command on {label}?\n\n{command}");
                if !menu_views::confirm("Run command", &question, "Run") {
                    return self.to_window(key, "commandCancelled", Value::Null);
                }
                self.jobs.spawn(run_command(
                    client,
                    env_id.to_string(),
                    command,
                    key,
                    self.proxy.clone(),
                ));
            }
            _ => {}
        }
    }
}

/// Start a command, then poll it until it finishes, streaming updates to the window.
async fn run_command(
    client: api::Client,
    env: String,
    command: String,
    key: WinKey,
    proxy: EventLoopProxy<UserEvent>,
) {
    let send = |func: &'static str, arg: Value| {
        let _ = proxy.send_event(UserEvent::ToWindow {
            key: key.clone(),
            func,
            arg,
        });
    };
    let created = match client.run_command(&env, &command).await {
        Ok(v) => v,
        Err(e) => return send("commandFailed", json!({ "text": format!("{e:#}") })),
    };
    let Some(id) = created
        .pointer("/data/id")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return send(
            "commandFailed",
            json!({ "text": "The API did not return a command id" }),
        );
    };
    send("commandUpdate", created["data"].clone());
    let started = std::time::Instant::now();
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        match client.command(&id).await {
            Ok(v) => {
                let status = v
                    .pointer("/data/attributes/status")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                send("commandUpdate", v["data"].clone());
                if matches!(status, "command.success" | "command.failure") {
                    break;
                }
            }
            Err(e) => send("commandWarning", json!({ "text": format!("{e:#}") })),
        }
        if started.elapsed() > std::time::Duration::from_secs(30 * 60) {
            send(
                "commandWarning",
                json!({ "text": "Stopped watching after 30 minutes" }),
            );
            break;
        }
    }
    send("commandDone", Value::Null);
}

/// Hidden main menu so Cmd-C/V/X/A/Z/W work in windows (accessory apps have no
/// visible menu bar, but key equivalents still route through it).
fn install_edit_menu() {
    let menu = Menu::new();
    let app_menu = Submenu::new("LC Menubar", true);
    let _ = app_menu.append(&PredefinedMenuItem::close_window(None));
    let _ = app_menu.append(&PredefinedMenuItem::quit(None));
    let edit = Submenu::new("Edit", true);
    for item in [
        PredefinedMenuItem::undo(None),
        PredefinedMenuItem::redo(None),
        PredefinedMenuItem::separator(),
        PredefinedMenuItem::cut(None),
        PredefinedMenuItem::copy(None),
        PredefinedMenuItem::paste(None),
        PredefinedMenuItem::select_all(None),
    ] {
        let _ = edit.append(&item);
    }
    let _ = menu.append(&app_menu);
    let _ = menu.append(&edit);
    #[cfg(target_os = "macos")]
    menu.init_for_nsapp();
    std::mem::forget(menu); // must live for the whole program
}

/// Organizations in menu order: (account id, name).
fn orgs(s: &Snapshot) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = vec![];
    for a in &s.apps {
        if !out.iter().any(|(id, _)| id == &a.account) {
            out.push((a.account.clone(), a.org.clone()));
        }
    }
    out
}

/// The selected organization, if it still exists and there is a choice.
fn active_account(s: &Snapshot, settings: &Settings) -> Option<String> {
    let orgs = orgs(s);
    settings
        .active_account
        .clone()
        .filter(|a| orgs.len() > 1 && orgs.iter().any(|(id, _)| id == a))
}

/// The snapshot as the organization switch shows it.
fn active_view(s: &Snapshot, settings: &Settings) -> Snapshot {
    let Some(active) = active_account(s, settings) else {
        return s.clone();
    };
    let mut v = s.clone();
    v.apps.retain(|a| a.account == active);
    v.usage.retain(|(id, _, _)| *id == active);
    v
}

/// `jobs` also counts environments with failed queue jobs.
fn summary(s: &Snapshot, jobs: bool) -> String {
    let (mut building, mut failed, mut total) = (0, 0, 0);
    for (_, e) in s.environments() {
        if let Some(d) = &e.latest {
            total += 1;
            match d.phase() {
                Phase::Building => building += 1,
                Phase::Failed => failed += 1,
                _ => {}
            }
        }
    }
    if total == 0 {
        return match &s.error {
            Some(e) => truncate(e, 60),
            None => "No deployments yet".into(),
        };
    }
    let mut parts = vec![];
    if failed > 0 {
        parts.push(format!("{failed} failed"));
    }
    if building > 0 {
        parts.push(format!("{building} deploying"));
    }
    let with_jobs = if jobs { s.with_failed_jobs() } else { 0 };
    if with_jobs > 0 {
        parts.push(format!("{with_jobs} with failed jobs"));
    }
    if parts.is_empty() {
        parts.push(format!("All {total} deployed"));
    }
    parts.join(", ")
}

fn total_spend(s: &Snapshot) -> Option<String> {
    let first = s.usage.first()?;
    let currency = &first.2.currency;
    let cents: i64 = s
        .usage
        .iter()
        .filter(|u| &u.2.currency == currency)
        .map(|u| u.2.spend_cents)
        .sum();
    Some(api::fmt_money(cents, currency))
}

/// CPU for the compact row column: whole percent, "<1%" for tiny non-zero values.
fn fmt_pct_short(v: f64) -> String {
    if v > 0.0 && v < 1.0 {
        "<1%".into()
    } else {
        format!("{v:.0}%")
    }
}

/// "Failed jobs (n)" with one submenu per job: its details, Retry and Delete.
fn failed_jobs_menu(
    b: &mut B,
    env_id: &str,
    jobs: &[model::FailedJob],
    now: chrono::DateTime<Utc>,
) -> Submenu {
    let menu = Submenu::new(format!("Failed jobs ({})", jobs.len()), true);
    let act = |a: EnvAction| {
        Some(Action::Env {
            env_id: env_id.to_string(),
            action: a,
        })
    };
    let mut instance_ids: Vec<String> = jobs.iter().map(|j| j.instance_id.clone()).collect();
    instance_ids.sort();
    instance_ids.dedup();
    let _ = menu.append(&b.item(
        "Delete all",
        act(EnvAction::DeleteAllJobs {
            instance_ids,
            count: jobs.len(),
        }),
        None,
    ));
    let _ = menu.append(&PredefinedMenuItem::separator());
    for j in jobs.iter().take(20) {
        let mut title = truncate(&j.name, 40);
        if let Some(t) = j.failed_at {
            title.push_str(&format!("  ·  {}", ago(t, now)));
        }
        let job = Submenu::new(title, true);
        let mut info = vec![];
        if let Some(q) = &j.queue {
            info.push(format!("queue {q}"));
        }
        info.push(format!(
            "{} attempt{}",
            j.attempts,
            if j.attempts == 1 { "" } else { "s" }
        ));
        let _ = job.append(&b.item(&info.join(" · "), None, None));
        if let Some(e) = &j.exception {
            for l in model::wrap(first_line(e), 60, 3) {
                let _ = job.append(&b.item(&l, None, None));
            }
        }
        let _ = job.append(&PredefinedMenuItem::separator());
        let _ = job.append(&b.item(
            "Retry",
            act(EnvAction::RetryJob {
                instance_id: j.instance_id.clone(),
                job_id: j.id.clone(),
                name: j.name.clone(),
            }),
            None,
        ));
        let _ = job.append(&b.item(
            "Delete",
            act(EnvAction::DeleteJob {
                instance_id: j.instance_id.clone(),
                job_id: j.id.clone(),
                name: j.name.clone(),
            }),
            None,
        ));
        let _ = menu.append(&job);
    }
    if jobs.len() > 20 {
        let _ = menu.append(&b.item(&format!("{} more", jobs.len() - 20), None, None));
    }
    menu
}

/// This billing period's cost of `app`, from its organization's usage.
fn app_spend(s: &Snapshot, app: &model::Application) -> Option<String> {
    // Usage lists apps by `identifier`, which is the application id.
    let (_, _, u) = s.usage.iter().find(|(acc, _, _)| *acc == app.account)?;
    let (_, cents) = u.applications.iter().find(|(id, _)| *id == app.id)?;
    Some(api::fmt_money(*cents, &u.currency))
}

/// GitHub page of a commit, showing its diff.
fn commit_url(repo: &str, hash: &str) -> String {
    format!("https://github.com/{repo}/commit/{hash}")
}

/// "88%", or "112% ($3.40)" once bandwidth beyond the allowance costs extra.
fn fmt_bandwidth(pct: i64, u: &api::Usage) -> String {
    if u.bandwidth_cost_cents > 0 {
        format!(
            "{pct}% ({})",
            api::fmt_money(u.bandwidth_cost_cents, &u.currency)
        )
    } else {
        format!("{pct}%")
    }
}

/// Billing period as `1 – 30 Nov` (or `15 Oct – 14 Nov`); periods are in UTC.
fn fmt_period(from: chrono::DateTime<Utc>, to: chrono::DateTime<Utc>) -> String {
    use chrono::Datelike;
    if (from.year(), from.month()) == (to.year(), to.month()) {
        format!("{} – {}", from.format("%-d"), to.format("%-d %b"))
    } else if from.year() == to.year() {
        format!("{} – {}", from.format("%-d %b"), to.format("%-d %b"))
    } else {
        format!("{} – {}", from.format("%-d %b %Y"), to.format("%-d %b %Y"))
    }
}

const PERIODS: [Period; 4] = [Period::H1, Period::H6, Period::H24, Period::D7];

fn period_label(p: Period) -> &'static str {
    match p {
        Period::H1 => "last hour",
        Period::H6 => "last 6 hours",
        Period::H24 => "last 24 hours",
        Period::D7 => "last 7 days",
    }
}

// ---------------------------------------------------------------- menu building

struct Built {
    menu: Menu,
    actions: HashMap<MenuId, Action>,
    cards: Vec<(menu_views::Path, Card)>,
    rows: Vec<(menu_views::Path, menu_views::Row)>,
    signature: Vec<String>,
    /// Top-level items and whether the organization filter hides them.
    hidden: Vec<(menu_views::Path, bool)>,
    org_ids: Vec<Option<String>>,
}

impl Built {
    /// Install card views and row styles on the native items that are shown.
    /// Must run after every submenu has been attached to the menu.
    fn attach_cards(&self) {
        // A new menu gets new views: views still held by the previous menu's
        // items come up blank when moved over.
        #[cfg(target_os = "macos")]
        menu_views::forget_views();
        #[cfg(target_os = "macos")]
        menu_views::apply(self.menu.ns_menu(), &self.cards, &self.rows, &self.hidden);
    }
}

struct B {
    /// Top-level item index → account it belongs to (for the organization filter).
    owned: Vec<(usize, String)>,
    /// Everything that would make an in-place update wrong: action labels,
    /// enabled state and environment ids, in menu order.
    signature: Vec<String>,
    actions: HashMap<MenuId, Action>,
    cards: Vec<(menu_views::Path, Card)>,
    rows: Vec<(menu_views::Path, menu_views::Row)>,
}

impl B {
    fn item(&mut self, text: &str, action: Option<Action>, accel: Option<Accelerator>) -> MenuItem {
        // The action's payload is part of the layout: an in-place update keeps the
        // current items and their actions, so a changed payload needs a rebuild.
        self.signature.push(format!("{text}:{action:?}"));
        let it = MenuItem::new(text, action.is_some(), accel);
        if let Some(a) = action {
            self.actions.insert(it.id().clone(), a);
        }
        it
    }

    /// Placeholder in a submenu; returns its index for the path once the submenu
    /// is placed.
    fn placeholder_in_sub(sub: &Submenu) -> usize {
        let index = sub.items().len();
        let _ = sub.append(&MenuItem::new(" ", false, None));
        index
    }

    fn card_in_menu(&mut self, menu: &Menu, card: Card) {
        let index = menu.items().len();
        let _ = menu.append(&MenuItem::new(" ", false, None));
        self.cards.push((vec![index], card));
    }
}

/// Rendered PNGs by input hash, plus insertion order for eviction.
type ChartMemo = (HashMap<u64, Vec<u8>>, std::collections::VecDeque<u64>);

thread_local! {
    /// Rendered chart images by input (insertion order kept for eviction), so
    /// unchanged charts, and ranges switched back to, are not redrawn.
    static CHART_MEMO: std::cell::RefCell<ChartMemo> =
        std::cell::RefCell::new(Default::default());
}

const CHART_MEMO_CAP: usize = 256;

/// Memoize a chart render by a hash of its inputs.
fn chart_memo(
    key: impl std::hash::Hash,
    render: impl FnOnce() -> Option<Vec<u8>>,
) -> Option<Vec<u8>> {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut h);
    charts::is_dark_palette().hash(&mut h);
    let k = h.finish();
    if let Some(v) = CHART_MEMO.with(|m| m.borrow().0.get(&k).cloned()) {
        return Some(v);
    }
    let v = render()?;
    CHART_MEMO.with(|m| {
        let mut m = m.borrow_mut();
        let (map, order) = &mut *m;
        map.insert(k, v.clone());
        order.push_back(k);
        while order.len() > CHART_MEMO_CAP {
            if let Some(old) = order.pop_front() {
                map.remove(&old);
            }
        }
    });
    Some(v)
}

fn bits(v: &[f64]) -> Vec<u64> {
    v.iter().map(|x| x.to_bits()).collect()
}

fn chart_w() -> f32 {
    (menu_views::CARD_W - 2.0 * menu_views::INSET) as f32
}

fn metric_cards(m: &Metrics, selected: Period) -> Vec<Card> {
    let mut cards = vec![];
    // Data from another range is shown dimmed until the selected one arrives.
    let dim = m.period != selected;
    let loading = format!("Loading {}…", period_label(selected));
    let range = period_label(m.period);
    let pct_card =
        |title: &str, hue: charts::Hue, metric: &Option<model::Metric>| -> Option<Card> {
            let metric = metric.as_ref()?;
            let series: Vec<Vec<f64>> = metric.series.iter().map(|s| s.points.clone()).collect();
            let now = metric
                .series
                .iter()
                .filter_map(|s| s.last())
                .reduce(f64::max);
            let peak = metric
                .series
                .iter()
                .filter_map(|s| s.peak())
                .reduce(f64::max);
            let avg = metric
                .series
                .iter()
                .filter_map(|s| s.average)
                .reduce(f64::max);
            // A fixed 0–100 % scale, as in Laravel Cloud's dashboard: 30 % looks like 30 %.
            let key: Vec<Vec<u64>> = series.iter().map(|s| bits(s)).collect();
            let png = chart_memo(("line100", key, hue as u8), || {
                charts::line_chart(&series, hue, 100.0, chart_w(), 40.0)
            })?;
            let mut caption = vec![];
            if let Some(a) = avg {
                caption.push(format!("avg {}", fmt_pct(Some(a))));
            }
            caption.push(format!("peak {}", fmt_pct(peak)));
            if metric.series.len() > 1 {
                caption.push(format!("{} instances", metric.series.len()));
            }
            caption.push(range.to_string());
            Some(Card::Chart {
                title: title.into(),
                value: fmt_pct(now),
                caption: if dim {
                    loading.clone()
                } else {
                    caption.join(" · ")
                },
                png,
                chart_h: 40.0,
                dim,
            })
        };
    cards.extend(pct_card("CPU", charts::Hue::Blue, &m.cpu));
    cards.extend(pct_card("Memory", charts::Hue::Teal, &m.memory));

    if let Some(req) = &m.requests {
        let len = req.series.iter().map(|s| s.points.len()).max().unwrap_or(0);
        let mut total = vec![0.0; len];
        let mut errors = vec![0.0; len];
        for s in &req.series {
            let offset = len - s.points.len();
            let is_error = s.label.trim_start().starts_with('5');
            for (i, v) in s.points.iter().enumerate() {
                total[offset + i] += v;
                if is_error {
                    errors[offset + i] += v;
                }
            }
        }
        let sum = req
            .total
            .unwrap_or_else(|| req.series.iter().filter_map(|s| s.average).sum());
        let err_sum: f64 = req
            .series
            .iter()
            .filter(|s| s.label.trim_start().starts_with('5'))
            .filter_map(|s| s.average)
            .sum();
        let caption = if sum > 0.0 {
            format!(
                "5xx {} ({:.1}%) · {range}",
                fmt_count(err_sum),
                err_sum / sum * 100.0
            )
        } else {
            format!("No requests · {range}")
        };
        if let Some(png) = chart_memo(("bars", bits(&total), bits(&errors)), || {
            charts::bar_chart(&total, &errors, chart_w(), 32.0)
        }) {
            let caption = if dim { loading.clone() } else { caption };
            cards.push(Card::Chart {
                title: "Requests".into(),
                value: fmt_count(sum),
                caption,
                png,
                chart_h: 32.0,
                dim,
            });
        }
    }

    let now = |metric: &Option<model::Metric>| {
        metric
            .as_ref()
            .map(|m| fmt_count(m.series.iter().filter_map(|s| s.last()).sum()))
    };
    let mut stats = vec![];
    if let Some(r) = now(&m.replicas) {
        stats.push(("Replicas".to_string(), r));
    }
    if let Some(w) = now(&m.workers) {
        stats.push(("Web workers".to_string(), w));
    }
    if !stats.is_empty() {
        cards.push(Card::Stats { items: stats });
    }
    cards
}

/// Credits for the About dialog and Settings.
const AUTHOR_URL: &str = "https://github.com/mstaack";
const ABOUT_TEXT: &str = "Made by Max in Hamburg, Germany (github.com/mstaack), 100% vibe-coded with Claude.\n\nLC Menubar is an independent project, not affiliated with Laravel Holdings Inc.";

/// Text next to the status dot, when enabled: the deploying environment, else the
/// total spend, optionally with its billing period.
fn menu_title(view: &Snapshot, settings: &Settings) -> Option<String> {
    if settings.show_deploying_in_menu_bar {
        let building: Vec<_> = view
            .environments()
            .filter(|(_, e)| {
                e.latest
                    .as_ref()
                    .is_some_and(|d| d.phase() == Phase::Building)
            })
            .collect();
        match building.as_slice() {
            [] => {}
            [(app, env)] => return Some(truncate(&format!("{} · {}", app.name, env.name), 28)),
            many => return Some(format!("{} deploying", many.len())),
        }
    }
    if !settings.show_spend_in_menu_bar {
        return None;
    }
    let spend = total_spend(view)?;
    let period = settings
        .show_period_in_menu_bar
        .then(|| shared_period(view))
        .flatten();
    Some(match period {
        Some(p) => format!("{spend} · {p}"),
        None => spend,
    })
}

/// The billing period of the spend total, when all organizations share it.
fn shared_period(s: &Snapshot) -> Option<String> {
    let (from, to) = s.usage.first()?.2.period?;
    s.usage
        .iter()
        .all(|u| u.2.period == Some((from, to)))
        .then(|| fmt_period(from, to))
}

/// Projects in menu order.
fn sorted_apps(apps: &[model::Application], sort: ProjectSort) -> Vec<&model::Application> {
    let mut out: Vec<_> = apps.iter().collect();
    match sort {
        ProjectSort::Cloud => {}
        ProjectSort::Name => out.sort_by_cached_key(|a| a.name.to_lowercase()),
        ProjectSort::Recent => out.sort_by_cached_key(|a| {
            std::cmp::Reverse(
                a.environments
                    .iter()
                    .filter_map(|e| e.latest.as_ref()?.when())
                    .max(),
            )
        }),
    }
    out
}

/// Domains offered under "Open site". With `hide_cloud`, the laravel.cloud domain
/// is left out when the environment has a custom domain.
fn site_domains(domains: &[String], hide_cloud: bool) -> Vec<&str> {
    let cloud = |d: &str| d.ends_with(".laravel.cloud");
    let custom = domains.iter().any(|d| !cloud(d));
    domains
        .iter()
        .map(String::as_str)
        .filter(|d| !(hide_cloud && custom && cloud(d)))
        .collect()
}

fn deployment_card(env: &Environment, now: chrono::DateTime<Utc>) -> Card {
    let Some(d) = &env.latest else {
        return Card::Status {
            title: "No deployments yet".into(),
            dot: Some(charts::NEUTRAL),
            lines: vec![(format!("Environment {}", env.status), Tone::Muted)],
        };
    };
    let phase = d.phase();
    let mut lines = vec![];
    let msg = first_line(&d.commit_message);
    if !msg.is_empty() {
        lines.push((truncate(msg, 48), Tone::Primary));
    }
    let mut meta = format!("{} · {}", d.short_hash(), d.branch);
    if let Some(a) = &d.commit_author {
        meta.push_str(&format!(" · {a}"));
    }
    lines.push((meta, Tone::Mono));
    let mut when = vec![];
    if let Some(t) = d.when() {
        when.push(ago(t, now));
    }
    if let (Some(s), Some(f)) = (d.started_at, d.finished_at) {
        let secs = (f - s).num_seconds().max(0);
        when.push(format!("took {}m {:02}s", secs / 60, secs % 60));
    }
    if env.status != "running" {
        when.push(format!("environment {}", env.status));
    }
    lines.push((when.join(" · "), Tone::Secondary));
    let runtime = d.runtime.summary();
    if !runtime.is_empty() {
        lines.push((runtime, Tone::Muted));
    }
    if let Some(r) = d
        .failure_reason
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
    {
        // Red only for failed deployments; Cloud also sets a reason on others.
        let tone = if phase == Phase::Failed {
            Tone::Negative
        } else {
            Tone::Secondary
        };
        for l in model::wrap(r, 52, 4) {
            lines.push((l, tone));
        }
    }
    Card::Status {
        title: phase.label().into(),
        dot: Some(phase.color()),
        lines,
    }
}

/// `update`: a newer version to offer, and whether it is being installed.
fn build_menu(
    s: &Snapshot,
    settings: &Settings,
    loading: bool,
    update: Option<(&str, bool)>,
) -> Built {
    let menu = Menu::new();
    let mut b = B {
        owned: vec![],
        signature: vec![],
        actions: HashMap::new(),
        cards: vec![],
        rows: vec![],
    };
    let now = Utc::now();

    let full = s;
    let view = active_view(full, settings);
    let s = &view;
    let active = active_account(full, settings);
    let org_list = orgs(full);
    let org_ids: Vec<Option<String>> = std::iter::once(None)
        .chain(org_list.iter().map(|(id, _)| Some(id.clone())))
        .collect();

    // Header card: overall state.
    let light = s.light(settings.failed_jobs_red);
    let dot_color = match light {
        Light::Green => charts::POSITIVE,
        Light::Yellow => charts::WARNING,
        Light::Red => charts::NEGATIVE,
        Light::Grey => charts::NEUTRAL,
    };
    let mut lines = vec![];
    if let Some(at) = s.fetched_at {
        lines.push((
            format!("Updated {}", at.with_timezone(&Local).format("%H:%M:%S")),
            Tone::Secondary,
        ));
    }
    for (org, err) in &s.org_errors {
        lines.push((truncate(&format!("{org}: {err}"), 52), Tone::Negative));
    }
    if let Some(err) = s.error.as_ref().filter(|e| {
        !s.org_errors
            .iter()
            .any(|(o, x)| e.contains(o.as_str()) && e.contains(x.as_str()))
    }) {
        lines.push((truncate(err, 52), Tone::Negative));
    }
    b.card_in_menu(
        &menu,
        Card::Status {
            title: if loading {
                "Loading".into()
            } else {
                summary(s, settings.failed_jobs_red)
            },
            dot: Some(dot_color),
            lines,
        },
    );

    // Organization switch. Every organization's rows stay in the menu and are
    // hidden or shown, so switching is instant and works while the menu is open.
    let multi_org = org_list.len() > 1;
    if multi_org {
        let selected = org_ids.iter().position(|id| *id == active).unwrap_or(0);
        let labels = std::iter::once("All".to_string())
            .chain(org_list.iter().map(|(_, n)| n.clone()))
            .collect();
        b.card_in_menu(
            &menu,
            Card::Segments {
                kind: menu_views::Segment::Org,
                title: "Organization".into(),
                labels,
                selected,
            },
        );
        b.signature.push(format!("orgs:{org_list:?}"));
    }

    let s = full;
    for app in sorted_apps(&s.apps, settings.project_sort) {
        let envs: Vec<_> = app
            .environments
            .iter()
            .filter(|e| !s.hidden.contains(&e.id))
            .collect();
        if envs.is_empty() {
            continue;
        }
        b.owned.push((menu.items().len(), app.account.clone()));
        let _ = menu.append(&PredefinedMenuItem::separator());
        let heading = if multi_org && active.is_none() {
            format!("{}  ·  {}", app.name, app.org)
        } else {
            app.name.clone()
        };
        b.owned.push((menu.items().len(), app.account.clone()));
        let right = settings.show_spend.then(|| app_spend(s, app)).flatten();
        b.card_in_menu(
            &menu,
            Card::Heading {
                text: heading,
                right,
            },
        );

        for env in envs {
            let mut meta = vec![];
            if let Some(d) = &env.latest {
                meta.push(d.branch.clone());
                if let Some(t) = d.when() {
                    meta.push(ago(t, now));
                }
            } else {
                meta.push("no deployments".into());
            }
            if let Some(n) = env
                .details
                .as_ref()
                .map(|d| d.failed_jobs.len())
                .filter(|n| *n > 0)
            {
                // First, so the row's truncation never hides it.
                meta.insert(
                    0,
                    format!("{n} failed job{}", if n == 1 { "" } else { "s" }),
                );
            }
            let cpu = env
                .metrics
                .as_ref()
                .filter(|_| settings.metrics_enabled && settings.show_cpu_in_menu)
                .and_then(|m| m.cpu_now())
                .map(|c| format!("CPU {}", fmt_pct_short(c)));
            let replicas = env
                .metrics
                .as_ref()
                .filter(|_| settings.metrics_enabled && settings.show_replicas_in_menu)
                .and_then(|m| m.replicas.as_ref())
                .map(|r| r.series.iter().filter_map(|s| s.last()).sum::<f64>())
                .filter(|n| *n > 0.0)
                .map(|n| format!("{}×", fmt_count(n)));
            let right = [cpu, replicas]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ");
            let sub = Submenu::new(format!("{}   {}", env.name, meta.join(" · ")), true);
            let mut sub_cards: Vec<(usize, Card)> = vec![];
            let row = menu_views::Row {
                dot: env
                    .latest
                    .as_ref()
                    .map(|d| d.phase().color())
                    .unwrap_or(charts::NEUTRAL),
                name: env.name.clone(),
                meta: meta.join(" · "),
                right,
            };

            // Submenu: deployment card, metrics cards, range, actions.
            sub_cards.push((B::placeholder_in_sub(&sub), deployment_card(env, now)));
            if env.latest.is_some() {
                let _ = sub.append(&b.item(
                    "Deployment log",
                    Some(Action::Window(WinKey::DeployLog(env.id.clone()))),
                    None,
                ));
            }
            if let Some((d, reason)) = env.latest.as_ref().and_then(|d| {
                let r = d.failure_reason.as_deref()?.trim();
                (d.phase() == Phase::Failed && !r.is_empty()).then_some((d, r))
            }) {
                let _ = sub.append(&b.item(
                    "Show error",
                    Some(Action::ShowText {
                        title: format!("Deployment {} failed", d.short_hash()),
                        // A dialog can't scroll; Copy error has the full text.
                        text: truncate(reason, 2000),
                    }),
                    None,
                ));
                let _ =
                    sub.append(&b.item("Copy error", Some(Action::Copy(reason.to_string())), None));
            }
            // The separator after the actions closes this group when there are no metrics.
            if env.latest.is_some() && settings.metrics_enabled {
                let _ = sub.append(&PredefinedMenuItem::separator());
            }
            if settings.metrics_enabled {
                match &env.metrics {
                    Some(m) => {
                        for card in metric_cards(m, settings.metrics_period) {
                            sub_cards.push((B::placeholder_in_sub(&sub), card));
                        }
                    }
                    None => {
                        let _ = sub.append(&MenuItem::new(
                            "Metrics loading or unavailable",
                            false,
                            None,
                        ));
                    }
                }
                let selected = PERIODS
                    .iter()
                    .position(|p| *p == settings.metrics_period)
                    .unwrap_or(0);
                let labels = PERIODS.iter().map(|p| p.as_str().to_string()).collect();
                sub_cards.push((
                    B::placeholder_in_sub(&sub),
                    Card::Segments {
                        kind: menu_views::Segment::Range,
                        title: "Range".into(),
                        labels,
                        selected,
                    },
                ));
            }
            let _ = sub.append(&PredefinedMenuItem::separator());

            let building = env
                .latest
                .as_ref()
                .is_some_and(|d| d.phase() == Phase::Building);
            let id = env.id.clone();
            let env_act = |a: EnvAction| {
                Some(Action::Env {
                    env_id: id.clone(),
                    action: a,
                })
            };
            let _ = sub.append(&b.item(
                if building {
                    "Deploying…"
                } else {
                    "Deploy now"
                },
                if building {
                    None
                } else {
                    env_act(EnvAction::Deploy)
                },
                None,
            ));
            // Switch branch & deploy: recent branches of the project, or any other.
            let current = env
                .latest
                .as_ref()
                .map(|d| d.branch.clone())
                .unwrap_or_default();
            let branch_menu = Submenu::new("Switch branch", !building);
            let choices = app.branch_choices();
            for branch in &choices {
                let is_current = *branch == current;
                let _ = branch_menu.append(&b.item(
                    &if is_current {
                        format!("{branch} (current)")
                    } else {
                        branch.clone()
                    },
                    (!is_current).then(|| Action::Env {
                        env_id: id.clone(),
                        action: EnvAction::SwitchBranch(Some(branch.clone())),
                    }),
                    None,
                ));
            }
            if !choices.is_empty() {
                let _ = branch_menu.append(&PredefinedMenuItem::separator());
            }
            let _ = branch_menu.append(&b.item(
                "Other branch",
                env_act(EnvAction::SwitchBranch(None)),
                None,
            ));
            let _ = sub.append(&branch_menu);
            let _ =
                sub.append(&b.item("Logs", Some(Action::Window(WinKey::Logs(id.clone()))), None));
            let _ = sub.append(&b.item(
                "Run command",
                Some(Action::Window(WinKey::Commands(id.clone()))),
                None,
            ));
            let _ = sub.append(&b.item(
                "Environment variables",
                Some(Action::Window(WinKey::Vars(id.clone()))),
                None,
            ));
            if let Some(jobs) = env
                .details
                .as_ref()
                .map(|d| &d.failed_jobs)
                .filter(|j| !j.is_empty())
            {
                let _ = sub.append(&failed_jobs_menu(&mut b, &id, jobs, now));
            }
            let _ = sub.append(&PredefinedMenuItem::separator());
            let site = |d: &str| Some(Action::OpenUrl(format!("https://{d}")));
            match site_domains(&env.domains, settings.hide_cloud_domain).as_slice() {
                [] => {}
                [domain] => {
                    let _ = sub.append(&b.item("Open site", site(domain), None));
                }
                domains => {
                    let sites = Submenu::new("Open site", true);
                    for d in domains {
                        let _ = sites.append(&b.item(d, site(d), None));
                    }
                    let _ = sub.append(&sites);
                }
            }
            if let Some(d) = env.latest.as_ref().filter(|d| !d.commit_hash.is_empty()) {
                let _ = sub.append(&match &app.repository {
                    Some(repo) => b.item(
                        "Open commit on GitHub",
                        Some(Action::OpenUrl(commit_url(repo, &d.commit_hash))),
                        None,
                    ),
                    None => b.item(
                        "Copy commit hash",
                        Some(Action::Copy(d.commit_hash.clone())),
                        None,
                    ),
                });
            }
            let _ = sub.append(&PredefinedMenuItem::separator());
            let stopped = matches!(env.status.as_str(), "stopped");
            let _ = sub.append(&b.item(
                if stopped {
                    "Start environment"
                } else {
                    "Stop environment"
                },
                env_act(if stopped {
                    EnvAction::Start
                } else {
                    EnvAction::Stop
                }),
                None,
            ));
            let _ = sub.append(&b.item("Purge edge cache", env_act(EnvAction::Purge), None));
            let top = menu.items().len();
            b.owned.push((top, app.account.clone()));
            let _ = menu.append(&sub);
            b.signature.push(format!("env:{}", env.id));
            b.rows.push((vec![top], row));
            for (i, card) in sub_cards {
                b.cards.push((vec![top, i], card));
            }
        }
    }

    if settings.show_spend && !s.usage.is_empty() {
        let _ = menu.append(&PredefinedMenuItem::separator());
        for (account, org, u) in &s.usage {
            b.owned.push((menu.items().len(), account.clone()));
            // Several organizations: name them; the period is the same month anyway.
            let label = if s.usage.len() > 1 && active.is_none() {
                format!("{} · spend", truncate(org, 20))
            } else {
                match u.period.map(|(from, to)| fmt_period(from, to)) {
                    Some(r) => format!("Spend {r}"),
                    None => "Spend this period".into(),
                }
            };
            let mut items = vec![(label, api::fmt_money(u.spend_cents, &u.currency))];
            if let Some(bw) = u.bandwidth_pct {
                items.push(("Bandwidth used".into(), fmt_bandwidth(bw, u)));
            }
            b.card_in_menu(&menu, Card::Stats { items });
        }
    }

    let _ = menu.append(&PredefinedMenuItem::separator());
    if let Some((version, installing)) = update {
        let _ = if installing {
            menu.append(&b.item(&format!("Installing LC Menubar {version}…"), None, None))
        } else {
            menu.append(&b.item(
                &format!("Update to LC Menubar {version}"),
                Some(Action::Update),
                None,
            ))
        };
    }
    let _ = menu.append(&b.item("Refresh", Some(Action::Refresh), "CmdOrCtrl+R".parse().ok()));
    let _ = menu.append(&b.item(
        "Open Laravel Cloud",
        Some(Action::OpenUrl(CLOUD_URL.into())),
        None,
    ));
    let _ = menu.append(&b.item(
        "Settings",
        Some(Action::Window(WinKey::Settings)),
        "CmdOrCtrl+,".parse().ok(),
    ));
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&b.item("About LC Menubar", Some(Action::About), None));
    let _ = menu.append(&b.item(
        "Quit LC Menubar",
        Some(Action::Quit),
        "CmdOrCtrl+Q".parse().ok(),
    ));

    let hidden = b
        .owned
        .iter()
        .map(|(i, account)| (vec![*i], active.as_ref().is_some_and(|a| a != account)))
        .collect();
    Built {
        menu,
        actions: b.actions,
        cards: b.cards,
        rows: b.rows,
        signature: b.signature,
        hidden,
        org_ids,
    }
}

/// Writes `icon_16x16.png` … `icon_512x512@2x.png` for `iconutil`.
fn write_iconset(dir: &str) {
    std::fs::create_dir_all(dir).expect("iconset dir");
    for pt in [16u32, 32, 128, 256, 512] {
        for (scale, suffix) in [(1u32, ""), (2, "@2x")] {
            let png = charts::app_icon_png(pt * scale).expect("icon");
            let path = format!("{dir}/icon_{pt}x{pt}{suffix}.png");
            std::fs::write(&path, png).expect("write icon");
        }
    }
}

/// Sample data for `--demo` and `--preview-cards`.
/// Log of the demo's latest deployment, in the API's shape.
fn demo_deploy_log() -> Value {
    let step = |status: &str, description: &str, output: Option<&str>, ms: i64| {
        json!({ "step": description.to_lowercase(), "status": status,
                "description": description, "output": output, "duration_ms": ms })
    };
    json!({
        "data": {
            "build": { "available": true, "steps": [
                step("finished", "Cloning repository", Some("Cloning into '/app'...\nHEAD is now at 4f2a9c1 Add order export"), 1840),
                step("finished", "Installing Composer dependencies", Some("Installing dependencies from lock file\nPackage operations: 112 installs, 0 updates, 0 removals\nGenerating optimized autoload files"), 21430),
                step("failed", "Running build commands", Some("> npm run build\n\nvite v6.0.7 building for production...\n✗ Build failed in 2.31s\nerror during build:\nCould not resolve \"./components/OrderExport\" from \"resources/js/app.ts\""), 9120),
                step("cancelled", "Pushing image", None, -1),
            ]},
            "deploy": { "available": false, "steps": [] },
        },
        "meta": { "deployment_status": "build.failed" },
    })
}

/// Instances and failed jobs for the demo's storefront production.
fn demo_details() -> model::EnvDetails {
    use model::{FailedJob, Instance};
    let instance = |id: &str, kind: &str| Instance {
        id: id.into(),
        kind: kind.into(),
    };
    let job = |id: &str, name: &str, mins: i64, e: &str| FailedJob {
        id: id.into(),
        instance_id: "i2".into(),
        name: name.into(),
        queue: Some("default".into()),
        attempts: 3,
        exception: Some(e.into()),
        failed_at: Some(Utc::now() - chrono::Duration::minutes(mins)),
    };
    model::EnvDetails {
        instances: vec![instance("i1", "app"), instance("i2", "managed_queue")],
        failed_jobs: vec![
            job(
                "j1",
                "App\\Jobs\\SyncInventory",
                8,
                "GuzzleHttp\\Exception\\ConnectException: cURL error 28: Operation timed out after 30001 milliseconds",
            ),
            job(
                "j2",
                "App\\Mail\\OrderShipped",
                95,
                "Symfony\\Component\\Mailer\\Exception\\TransportException: Connection refused",
            ),
        ],
    }
}

fn demo_snapshot(period: Period) -> Snapshot {
    use model::{Application, Deployment, Metric, Series};
    // Longer ranges show slower, broader waves so switching visibly changes the charts.
    let stretch = match period {
        Period::H1 => 1.0,
        Period::H6 => 2.2,
        Period::H24 => 4.0,
        Period::D7 => 7.0,
    };
    let wave = |base: f64, amp: f64, seed: f64| -> Vec<f64> {
        (0..60)
            .map(|i| {
                let x = i as f64 * stretch;
                (base + amp * (x / 7.0 + seed).sin() + amp * 0.45 * (x / 2.3 + seed * 2.0).cos())
                    .max(0.0)
            })
            .collect()
    };
    let metrics = |cpu: f64, mem: f64, req: f64, seed: f64| Metrics {
        period,
        cpu: Some(Metric {
            series: vec![Series {
                label: "web".into(),
                points: wave(cpu, cpu * 0.4, seed),
                average: Some(cpu),
            }],
            total: None,
        }),
        memory: Some(Metric {
            series: vec![Series {
                label: "".into(),
                points: wave(mem, mem * 0.05, seed),
                average: Some(mem),
            }],
            total: None,
        }),
        requests: Some(Metric {
            series: vec![
                Series {
                    label: "2xx".into(),
                    points: wave(req, req * 0.4, seed),
                    average: Some(req * 60.0),
                },
                Series {
                    label: "5xx".into(),
                    points: (0..60)
                        .map(|i| {
                            if (i + seed as usize) % 17 == 3 {
                                req * 0.02
                            } else {
                                0.0
                            }
                        })
                        .collect(),
                    average: Some(req * 0.2),
                },
            ],
            total: Some(req * 60.2),
        }),
        replicas: Some(Metric {
            series: vec![Series {
                label: "".into(),
                points: vec![2.0, 3.0, 2.0],
                average: None,
            }],
            total: None,
        }),
        workers: Some(Metric {
            series: vec![Series {
                label: "".into(),
                points: vec![8.0],
                average: None,
            }],
            total: None,
        }),
    };
    let dep = |status: &str, branch: &str, msg: &str, mins: i64| Deployment {
        id: format!("d-{branch}-{mins}"),
        status: status.into(),
        branch: branch.into(),
        commit_hash: "8f3c2a91d4e2".into(),
        commit_message: msg.into(),
        commit_author: Some("Mia Lorenz".into()),
        failure_reason: (status == "build.failed").then(|| {
            "npm run build exited with code 1\n\n\
                 [vite]: Rollup failed to resolve import \"@/components/CheckoutSummary.vue\" \
                 from \"/var/www/html/resources/js/Pages/Checkout/Index.vue\". This is most \
                 likely unintended because it can break your application at runtime."
                .into()
        }),
        started_at: Some(Utc::now() - chrono::Duration::minutes(mins + 3)),
        finished_at: (status != "build.running")
            .then(|| Utc::now() - chrono::Duration::minutes(mins)),
        runtime: model::Runtime {
            php: Some("8.4".into()),
            node: Some("22".into()),
            octane: branch == "main",
            hibernation: false,
        },
    };
    let env = |id: &str, name: &str, d: Deployment, m: Option<Metrics>| Environment {
        id: id.into(),
        name: name.into(),
        status: "running".into(),
        domains: if name == "production" {
            vec![
                "example.com".into(),
                "www.example.com".into(),
                format!("{name}.example.laravel.cloud"),
            ]
        } else {
            vec![format!("{name}.example.laravel.cloud")]
        },
        recent_branches: vec![d.branch.clone(), "release/2.4".into()],
        latest: Some(d),
        metrics: m,
        details: None,
    };
    let usage = api::Usage {
        currency: "USD".into(),
        spend_cents: 4_812,
        bandwidth_pct: Some(112),
        bandwidth_cost_cents: 340,
        credits: None,
        alert: Some((10_000, 52)),
        applications: vec![("app1".into(), 3_140), ("app2".into(), 1_672)],
        period: {
            use chrono::{Datelike, TimeZone};
            let now = Utc::now();
            let start = Utc
                .with_ymd_and_hms(now.year(), now.month(), 1, 0, 0, 0)
                .unwrap();
            let next = start + chrono::Months::new(1);
            Some((start, next - chrono::Duration::seconds(1)))
        },
    };
    Snapshot {
        apps: vec![
            Application {
                id: "app1".into(),
                account: "demo".into(),
                org: "Northwind".into(),
                name: "storefront".into(),
                default_branch: Some("main".into()),
                repository: Some("northwind/shop".into()),
                environments: vec![
                    env(
                        "e1",
                        "production",
                        dep(
                            "deployment.succeeded",
                            "main",
                            "Cache product listings per locale",
                            14,
                        ),
                        Some(metrics(23.0, 61.0, 410.0, 0.0)),
                    )
                    .with_details(demo_details()),
                    env(
                        "e2",
                        "staging",
                        dep(
                            "build.running",
                            "feature/gift-card-checkout",
                            "Add gift card checkout",
                            1,
                        ),
                        Some(metrics(6.0, 38.0, 12.0, 1.3)),
                    ),
                ],
            },
            Application {
                id: "app2".into(),
                account: "demo".into(),
                org: "Northwind".into(),
                name: "admin-api".into(),
                default_branch: None,
                repository: None,
                environments: vec![env(
                    "e3",
                    "production",
                    dep("build.failed", "main", "Upgrade to Laravel 13", 52),
                    Some(metrics(0.4, 18.0, 35.0, 2.1)),
                )],
            },
            Application {
                id: "app3".into(),
                account: "demo2".into(),
                org: "Acme".into(),
                name: "marketing-site".into(),
                default_branch: None,
                repository: None,
                environments: vec![env(
                    "e4",
                    "production",
                    dep("deployment.succeeded", "main", "New pricing page", 180),
                    Some(metrics(11.0, 44.0, 220.0, 0.7)),
                )],
            },
        ],
        error: None,
        fetched_at: Some(Utc::now()),
        hidden: Default::default(),
        usage: vec![
            ("demo".into(), "Northwind".into(), usage.clone()),
            (
                "demo2".into(),
                "Acme".into(),
                api::Usage {
                    spend_cents: 1_207,
                    bandwidth_pct: Some(9),
                    bandwidth_cost_cents: 0,
                    applications: vec![("app3".into(), 1_207)],
                    ..usage
                },
            ),
        ],
        org_errors: vec![],
    }
}

/// Development helper: render sample cards to PNG files in `dir`.
fn preview_cards(dir: &str) {
    use model::{Metric, Series};
    let wave = |base: f64, amp: f64, n: usize| -> Vec<f64> {
        (0..n)
            .map(|i| {
                (base + amp * ((i as f64) / 7.0).sin() + amp * 0.4 * ((i as f64) / 2.3).cos())
                    .max(0.0)
            })
            .collect()
    };
    let m = Metrics {
        period: Period::H1,
        cpu: Some(Metric {
            series: vec![Series {
                label: "web".into(),
                points: wave(22.0, 9.0, 60),
                average: Some(21.4),
            }],
            total: None,
        }),
        memory: Some(Metric {
            series: vec![Series {
                label: "".into(),
                points: wave(61.0, 3.0, 60),
                average: Some(60.8),
            }],
            total: None,
        }),
        requests: Some(Metric {
            series: vec![
                Series {
                    label: "2xx".into(),
                    points: wave(420.0, 160.0, 60),
                    average: Some(24_812.0),
                },
                Series {
                    label: "5xx".into(),
                    points: (0..60)
                        .map(|i| if i % 17 == 3 { 6.0 } else { 0.0 })
                        .collect(),
                    average: Some(18.0),
                },
            ],
            total: Some(24_830.0),
        }),
        replicas: Some(Metric {
            series: vec![Series {
                label: "".into(),
                points: vec![2.0, 2.0, 3.0, 2.0],
                average: None,
            }],
            total: None,
        }),
        workers: Some(Metric {
            series: vec![Series {
                label: "".into(),
                points: vec![8.0],
                average: None,
            }],
            total: None,
        }),
    };
    let env = Environment {
        id: "e".into(),
        name: "production".into(),
        status: "running".into(),
        domains: vec![],
        latest: Some(model::Deployment {
            id: "d".into(),
            status: "deployment.succeeded".into(),
            branch: "main".into(),
            commit_hash: "8f3c2a91d4".into(),
            commit_message: "Cache product listings per locale".into(),
            commit_author: Some("Mia".into()),
            failure_reason: None,
            started_at: Some(Utc::now() - chrono::Duration::minutes(14)),
            finished_at: Some(Utc::now() - chrono::Duration::minutes(12)),
            runtime: Default::default(),
        }),
        metrics: None,
        details: None,
        recent_branches: vec![],
    };
    let mut cards = vec![deployment_card(&env, Utc::now())];
    cards.extend(metric_cards(&m, Period::H1));
    let _ = std::fs::create_dir_all(dir);
    for dark in [false, true] {
        for (i, c) in cards.iter().enumerate() {
            #[cfg(target_os = "macos")]
            if let Some(png) = menu_views::render_png(c, dark) {
                let path = format!("{dir}/card-{i}-{}.png", if dark { "dark" } else { "light" });
                let _ = std::fs::write(&path, png);
                println!("{path}");
            }
            #[cfg(not(target_os = "macos"))]
            let _ = (i, c, dark);
        }
    }
    let (rgba, w, h) = charts::row_icon(charts::POSITIVE, Some(&wave(22.0, 9.0, 60)));
    let _ = (rgba, w, h);
}

/// Status-bar icon: a single filled dot in the state's color.
/// Menu bar icon: template cloud plus colored status dot.
fn set_status_icon(tray: &TrayIcon, light: Light) {
    let dot = match light {
        Light::Green => Some(charts::POSITIVE),
        Light::Yellow => Some(charts::WARNING),
        Light::Red => Some(charts::NEGATIVE),
        Light::Grey => None,
    };
    #[cfg(target_os = "macos")]
    if let Some(item) = tray.ns_status_item() {
        menu_views::set_status_icon(&item, dot);
        return;
    }
    let (rgba, w, h) = charts::status_icon(true, dot, false);
    if let Ok(icon) = Icon::from_rgba(rgba, w, h) {
        let _ = tray.set_icon(Some(icon));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hides_the_cloud_domain_only_next_to_a_custom_one() {
        let both = ["example.com".to_string(), "shop.laravel.cloud".to_string()];
        assert_eq!(site_domains(&both, true), ["example.com"]);
        assert_eq!(
            site_domains(&both, false),
            ["example.com", "shop.laravel.cloud"]
        );
        let cloud = ["shop.laravel.cloud".to_string()];
        assert_eq!(site_domains(&cloud, true), ["shop.laravel.cloud"]);
    }

    #[test]
    fn sorts_projects() {
        let mut s = demo_snapshot(Period::H1);
        s.apps.truncate(3);
        let names = |sort| -> Vec<String> {
            sorted_apps(&s.apps, sort)
                .iter()
                .map(|a| a.name.clone())
                .collect()
        };
        let cloud: Vec<String> = s.apps.iter().map(|a| a.name.clone()).collect();
        assert_eq!(names(ProjectSort::Cloud), cloud);
        let mut by_name = cloud.clone();
        by_name.sort_by_key(|n| n.to_lowercase());
        assert_eq!(names(ProjectSort::Name), by_name);
        let latest = |a: &model::Application| {
            a.environments
                .iter()
                .filter_map(|e| e.latest.as_ref()?.when())
                .max()
        };
        let recent = sorted_apps(&s.apps, ProjectSort::Recent);
        assert!(recent.windows(2).all(|w| latest(w[0]) >= latest(w[1])));
    }

    #[test]
    fn menu_title_adds_billing_period_when_shared() {
        let d = |s: &str| s.parse::<chrono::DateTime<Utc>>().unwrap();
        let nov = Some((d("2026-11-01T00:00:00Z"), d("2026-11-30T23:59:59Z")));
        let mut s = demo_snapshot(Period::H1);
        s.usage.truncate(1);
        s.usage[0].2.period = nov;
        let mut settings = Settings {
            show_spend_in_menu_bar: true,
            ..Settings::default()
        };
        assert_eq!(menu_title(&s, &settings).as_deref(), Some("$48.12"));
        settings.show_period_in_menu_bar = true;
        assert_eq!(
            menu_title(&s, &settings).as_deref(),
            Some("$48.12 · 1 – 30 Nov")
        );
        let mut other = s.usage[0].clone();
        other.2.period = Some((d("2026-11-15T00:00:00Z"), d("2026-12-14T23:59:59Z")));
        s.usage.push(other);
        assert_eq!(menu_title(&s, &settings).as_deref(), Some("$96.24"));
        settings.show_spend_in_menu_bar = false;
        assert_eq!(menu_title(&s, &settings), None);
    }

    #[test]
    fn app_spend_matches_usage_by_application_id() {
        let s = demo_snapshot(Period::H1);
        let spend = |name: &str| {
            let app = s.apps.iter().find(|a| a.name == name).unwrap();
            app_spend(&s, app)
        };
        assert_eq!(spend("storefront").as_deref(), Some("$31.40"));
        assert_eq!(spend("marketing-site").as_deref(), Some("$12.07"));
    }

    #[test]
    fn formats_bandwidth_with_extra_cost_only_when_charged() {
        let mut u = api::Usage {
            currency: "USD".into(),
            spend_cents: 0,
            bandwidth_pct: Some(88),
            bandwidth_cost_cents: 0,
            credits: None,
            alert: None,
            applications: vec![],
            period: None,
        };
        assert_eq!(fmt_bandwidth(88, &u), "88%");
        u.bandwidth_cost_cents = 340;
        assert_eq!(fmt_bandwidth(112, &u), "112% ($3.40)");
    }

    #[test]
    fn formats_billing_period() {
        let d = |s: &str| s.parse::<chrono::DateTime<Utc>>().unwrap();
        assert_eq!(
            fmt_period(d("2026-11-01T00:00:00Z"), d("2026-11-30T23:59:59Z")),
            "1 – 30 Nov"
        );
        assert_eq!(
            fmt_period(d("2026-10-15T00:00:00Z"), d("2026-11-14T23:59:59Z")),
            "15 Oct – 14 Nov"
        );
        assert_eq!(
            fmt_period(d("2026-12-15T00:00:00Z"), d("2027-01-14T23:59:59Z")),
            "15 Dec 2026 – 14 Jan 2027"
        );
    }

    #[test]
    fn builds_commit_url() {
        assert_eq!(
            commit_url("acme/shop", "abc123"),
            "https://github.com/acme/shop/commit/abc123"
        );
    }
}
