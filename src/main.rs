#![cfg_attr(windows, windows_subsystem = "windows")]

mod config;
mod control;
mod icon;
mod platform;
mod seal;
#[cfg(target_os = "macos")]
mod tls;
mod tunnel;

use config::Vpn;
use control::Command;
use serde_json::{json, Value};
use platform::{alert, confirm, confirm_risky, notify};
use std::collections::{HashMap, VecDeque};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tao::dpi::{LogicalPosition, LogicalSize};
use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget};
#[cfg(target_os = "macos")]
use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
use tao::window::{Window, WindowBuilder};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{TrayIcon, TrayIconBuilder};
use tunnel::{Auth, Tunnel};
use wry::cookie::{Cookie, Expiration};
use wry::{PageLoadEvent, WebView, WebViewBuilder};
#[cfg(windows)]
use wry::WebContext;
#[cfg(target_os = "macos")]
use wry::WebViewBuilderExtDarwin;

const SESSION_COOKIE: &str = "SVPNCOOKIE";

pub enum UserEvent {
    Menu(MenuEvent),
    /// Look for the FortiGate session cookie. `Some(attempt)` comes from the
    /// polling timer and reschedules itself; `None` comes from a page load.
    AuthCheck(String, Option<u64>),
    /// FortiGate finished SAML and redirected to 127.0.0.1:8020/?id=…
    /// (the id is empty if the redirect didn't carry one).
    AuthSamlId(String, String),
    /// The SAML id was exchanged this long ago and still no session cookie:
    /// the gateway didn't accept the sign-in.
    AuthFailed(String, u64),
    /// Sign-in didn't complete silently; show the window to the user.
    AuthReveal(String, u64),
    Form(String),
    /// Username/password window for VPNs that don't use SSO: the VPN's id
    /// and what the window sent.
    Login(String, String),
    TunnelLine(u64, String),
    TunnelExited(u64, Option<i32>),
    /// Time for the next automatic reconnect attempt; the u64 matches that
    /// VPN's `Conn::reconnect_token` unless the attempt was cancelled since.
    Reconnect(String, u64),
    /// A request from fortibar-mcp (an AI agent), answered on the sender.
    Control(Command, mpsc::Sender<Value>),
    /// Notifications were blocked or unblocked for FortiBar.
    NotificationsChanged,
}

/// Where one VPN's connection is. A VPN with no `Conn` is disconnected.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    SigningIn,
    Connecting,
    Connected,
    Disconnecting,
    /// The tunnel dropped and auto-reconnect is waiting to try again.
    Reconnecting,
}

/// Waits before each automatic reconnect attempt; the last repeats.
const RECONNECT_DELAYS: [u64; 5] = [2, 5, 15, 30, 60];
/// Gives up after this many attempts in a row (about 7 minutes).
const MAX_RECONNECTS: u32 = 10;
/// A tunnel that stayed up this long counts as working again, so the next
/// drop starts the attempts from the beginning.
const STABLE_AFTER: Duration = Duration::from_secs(60);
/// How long the gateway gets to issue the session cookie once it has handed
/// back a SAML id.
const SAML_EXCHANGE_TIMEOUT: Duration = Duration::from_secs(10);

type Target = EventLoopWindowTarget<UserEvent>;

/// One per VPN, kept alive (hidden) for the app's lifetime so session-only
/// Microsoft cookies stay in memory between connects.
struct AuthWindow {
    window: Window,
    webview: WebView,
    /// This VPN's WebView2 profile folder; must outlive the webview.
    #[cfg(windows)]
    _context: WebContext,
}

/// Credentials the tunnel was started with, kept until it's up so a
/// certificate-trust retry doesn't ask again and a typed password can be
/// saved once it's proven right.
struct PasswordLogin {
    username: String,
    password: String,
    typed: bool,
}

/// One VPN's connection, from sign-in until its tunnel is down. Several VPNs
/// can each have one at the same time.
struct Conn {
    phase: Phase,
    tunnel: Option<Tunnel>,
    /// Connect again once the tunnel being taken down has gone.
    restart: bool,
    /// Certificate digest openfortivpn asked us to trust, if any.
    pending_cert: Option<String>,
    sudo_failed: bool,
    /// The gateway rejected the username or password.
    auth_failed: bool,
    password_login: Option<PasswordLogin>,
    /// The current SSO sign-in attempt, so stale timers are ignored.
    attempt: u64,
    /// The current SSO sign-in has already been restarted once because the
    /// gateway didn't issue a session cookie.
    saml_retried: bool,
    /// The sign-in / tunnel in progress is an automatic reconnect.
    reconnecting: bool,
    /// Automatic reconnect attempts in a row.
    retries: u32,
    reconnect_token: u64,
    connected_at: Option<Instant>,
    /// Already told the user that some of this tunnel's routes belong to
    /// another VPN or network.
    routes_warned: bool,
}

impl Conn {
    fn new(phase: Phase) -> Conn {
        Conn {
            phase,
            tunnel: None,
            restart: false,
            pending_cert: None,
            sudo_failed: false,
            auth_failed: false,
            password_login: None,
            attempt: 0,
            saml_retried: false,
            reconnecting: false,
            retries: 0,
            reconnect_token: 0,
            connected_at: None,
            routes_warned: false,
        }
    }
}

struct App {
    proxy: EventLoopProxy<UserEvent>,
    vpns: Vec<Vpn>,
    tray: Option<TrayIcon>,
    _app_menu: Option<Menu>,
    auth: HashMap<String, AuthWindow>,
    /// The add/edit window, and the id of the VPN it edits (None: a new one).
    form: Option<(Window, WebView, Option<String>)>,
    /// Password prompts, by VPN id.
    login: HashMap<String, (Window, WebView)>,
    /// Connections by VPN id.
    conns: HashMap<String, Conn>,
    /// Hands out sign-in attempts, tunnel sessions and reconnect tokens, so
    /// events from an old one can't be mistaken for the current one.
    seq: u64,
    /// Each VPN's tunnel output.
    logs: HashMap<String, VecDeque<String>>,
    /// Why each VPN's last connect attempt failed or dropped, for AI agents,
    /// which can't see the alert.
    errors: HashMap<String, String>,
    /// The VPN that failed most recently.
    last_error_vpn: Option<String>,
}

fn main() {
    #[allow(unused_mut)]
    let mut event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    #[cfg(target_os = "macos")]
    event_loop.set_activation_policy(ActivationPolicy::Accessory);

    // Refresh the login item's recorded path in case the app was moved.
    if platform::launch_at_login() {
        platform::set_launch_at_login(true);
    }

    let proxy = event_loop.create_proxy();
    let notify_proxy = proxy.clone();
    platform::init_notifications(move || {
        let _ = notify_proxy.send_event(UserEvent::NotificationsChanged);
    });
    platform::set_notifications_muted(!notifications_wanted());
    let menu_proxy = proxy.clone();
    MenuEvent::set_event_handler(Some(move |e| {
        let _ = menu_proxy.send_event(UserEvent::Menu(e));
    }));

    let mut app = App {
        proxy,
        vpns: config::load(),
        tray: None,
        _app_menu: None,
        auth: HashMap::new(),
        form: None,
        login: HashMap::new(),
        conns: HashMap::new(),
        seq: 0,
        logs: HashMap::new(),
        errors: HashMap::new(),
        last_error_vpn: None,
    };
    control::start(app.proxy.clone());
    // Older builds saved Microsoft session cookies unencrypted. Encrypt them
    // all now, not just when each VPN next signs in. Off the main thread, since
    // macOS may ask for the login password before the key can be read.
    std::thread::spawn(|| seal::migrate_dir(&config::data_dir(), "cookies"));

    event_loop.run(move |event, target, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::NewEvents(StartCause::Init) => app.init(target),
            Event::UserEvent(UserEvent::Menu(e)) => {
                if app.on_menu(target, e.id.0.as_str()) {
                    *control_flow = ControlFlow::Exit;
                }
            }
            Event::UserEvent(e) => app.on_event(target, e),
            Event::WindowEvent { window_id, event: WindowEvent::CloseRequested, .. } => {
                if app.form.as_ref().is_some_and(|(w, ..)| w.id() == window_id) {
                    app.form = None;
                } else if let Some(id) =
                    app.login.iter().find(|(_, (w, _))| w.id() == window_id).map(|(id, _)| id.clone())
                {
                    app.cancel_login(&id);
                } else if let Some(id) =
                    app.auth.iter().find(|(_, a)| a.window.id() == window_id).map(|(id, _)| id.clone())
                {
                    app.auth[&id].window.set_visible(false);
                    if app.phase(&id) == Some(Phase::SigningIn) {
                        app.conns.remove(&id);
                        app.refresh();
                    }
                }
            }
            _ => {}
        }
    });
}

impl App {
    #[cfg(windows)]
    fn init(&mut self, _target: &Target) {
        self.create_tray();
    }

    #[cfg(target_os = "macos")]
    fn init(&mut self, target: &Target) {
        // wry registers its delegate class lazily; build a throwaway webview
        // so it exists, then teach it to accept pinned gateway certificates.
        if let Ok(w) = WindowBuilder::new().with_visible(false).build(target) {
            let _ = WebViewBuilder::new().build(&w);
        }
        tls::install();
        tls::set_pins(&self.vpns);

        // Accessory apps have no visible menu bar, but WKWebView still needs
        // an Edit menu for ⌘C/⌘V/⌘A to work in the sign-in and form windows.
        let app_menu = Menu::new();
        let app_sub = Submenu::new("FortiBar", true);
        let edit = Submenu::new("Edit", true);
        let _ = edit.append_items(&[
            &PredefinedMenuItem::undo(None),
            &PredefinedMenuItem::redo(None),
            &PredefinedMenuItem::separator(),
            &PredefinedMenuItem::cut(None),
            &PredefinedMenuItem::copy(None),
            &PredefinedMenuItem::paste(None),
            &PredefinedMenuItem::select_all(None),
        ]);
        let _ = app_menu.append_items(&[&app_sub, &edit]);
        app_menu.init_for_nsapp();
        self._app_menu = Some(app_menu);
        self.create_tray();
    }

    fn create_tray(&mut self) {
        self.tray = TrayIconBuilder::new()
            .with_icon(icon::shield(false))
            .with_icon_as_template(true)
            .with_tooltip("FortiBar")
            .with_menu(Box::new(self.build_menu()))
            .build()
            .ok();
    }

    fn vpn(&self, id: &str) -> Option<&Vpn> {
        self.vpns.iter().find(|v| v.id == id)
    }

    fn save_vpns(&self) {
        if let Err(e) = config::save(&self.vpns) {
            alert("FortiBar couldn't save your VPNs", &e.to_string());
        }
    }

    fn vpn_name(&self, id: &str) -> String {
        self.vpn(id).map(|v| v.name.clone()).unwrap_or_default()
    }

    fn phase(&self, id: &str) -> Option<Phase> {
        self.conns.get(id).map(|c| c.phase)
    }

    fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    /// This VPN's connection, made if it has none yet.
    fn conn(&mut self, id: &str) -> &mut Conn {
        self.conns.entry(id.to_string()).or_insert_with(|| Conn::new(Phase::SigningIn))
    }

    /// The VPN whose tunnel is `session`.
    fn session_vpn(&self, session: u64) -> Option<String> {
        self.conns
            .iter()
            .find(|(_, c)| c.tunnel.as_ref().is_some_and(|t| t.session == session))
            .map(|(id, _)| id.clone())
    }

    /// Ids with a connection, in the order the VPNs are listed.
    fn conn_ids(&self) -> Vec<String> {
        self.vpns.iter().filter(|v| self.conns.contains_key(&v.id)).map(|v| v.id.clone()).collect()
    }

    fn later(&self, delay: Duration, event: UserEvent) {
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            std::thread::sleep(delay);
            let _ = proxy.send_event(event);
        });
    }

    // ---- menu -----------------------------------------------------------

    fn build_menu(&self) -> Menu {
        let menu = Menu::new();
        let ids = self.conn_ids();
        if ids.is_empty() {
            let _ = menu.append(&MenuItem::new("Not connected", false, None));
        }
        for id in &ids {
            let _ = menu.append(&MenuItem::new(self.status_text(id), false, None));
        }
        let _ = menu.append(&PredefinedMenuItem::separator());
        self.append_items(&menu);
        menu
    }

    fn status_text(&self, id: &str) -> String {
        let name = self.vpn_name(id);
        match self.conns.get(id) {
            None => format!("{name}: not connected"),
            Some(c) => match c.phase {
                Phase::SigningIn => format!("Signing in to {name}…"),
                Phase::Connecting => format!("Connecting to {name}…"),
                Phase::Connected => format!("Connected to {name}"),
                Phase::Disconnecting => format!("Disconnecting from {name}…"),
                Phase::Reconnecting => format!("Reconnecting to {name}… (attempt {})", c.retries),
            },
        }
    }

    fn append_items(&self, menu: &Menu) {
        if self.vpns.is_empty() {
            let _ = menu.append(&MenuItem::new("No VPNs yet", false, None));
        }
        for v in &self.vpns {
            // Ticked while it's up or coming up; clicking it again turns it off.
            let checked = self.phase(&v.id).is_some_and(|p| p != Phase::Disconnecting);
            let _ = menu.append(&CheckMenuItem::with_id(format!("vpn:{}", v.id), &v.name, true, checked, None));
        }
        let _ = menu.append(&PredefinedMenuItem::separator());

        let title = if self.conns.len() > 1 { "Disconnect All" } else { "Disconnect" };
        let _ = menu.append(&MenuItem::with_id("disconnect", title, !self.conns.is_empty(), None));
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&MenuItem::with_id("add", "Add VPN…", true, None));

        if !self.vpns.is_empty() {
            for (prefix, title) in [("edit", "Edit VPN"), ("forget", "Forget Saved Login"), ("remove", "Remove VPN")] {
                let sub = Submenu::new(title, true);
                for v in &self.vpns {
                    let _ = sub.append(&MenuItem::with_id(format!("{prefix}:{}", v.id), &v.name, true, None));
                }
                let _ = menu.append(&sub);
            }
        }
        let has_log = self.logs.values().any(|l| !l.is_empty());
        let _ = menu.append(&MenuItem::with_id("log", "Show Log", has_log, None));
        let several = several_wanted();
        let _ = menu.append(&CheckMenuItem::with_id("several", "Multiple VPNs at Once", true, several, None));
        let login = platform::launch_at_login();
        let _ = menu.append(&CheckMenuItem::with_id("login", "Start at Login", true, login, None));
        // Windows has no notifications (the tray icon shows the state).
        #[cfg(target_os = "macos")]
        {
            let on = notifications_wanted() && !platform::notifications_denied();
            let _ = menu.append(&CheckMenuItem::with_id("notifications", "Notifications", true, on, None));
        }
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&MenuItem::with_id("quit", "Quit FortiBar", true, None));
    }

    fn refresh(&mut self) {
        #[cfg(target_os = "macos")]
        tls::set_pins(&self.vpns);
        let menu = self.build_menu();
        let ids = self.conn_ids();
        let connected: Vec<String> =
            ids.iter().filter(|id| self.phase(id) == Some(Phase::Connected)).map(|id| self.vpn_name(id)).collect();
        let busy = ids.len() > connected.len();
        // Title text shows next to the icon on macOS; Windows only has the
        // tooltip. tray-icon ignores a None title on macOS, leaving the old
        // one up, so "nothing" is an empty string.
        let mut title = connected.join(", ");
        if busy {
            title = if title.is_empty() { "…".to_string() } else { format!("{title} …") };
        }
        let tooltip = match ids.is_empty() {
            true => "FortiBar – Not connected".to_string(),
            false => format!(
                "FortiBar – {}",
                ids.iter().map(|id| self.status_text(id)).collect::<Vec<_>>().join("; ")
            ),
        };
        if let Some(tray) = &self.tray {
            tray.set_menu(Some(Box::new(menu)));
            let _ = tray.set_tooltip(Some(tooltip));
            tray.set_title(Some(title));
            let _ = tray.set_icon_with_as_template(Some(icon::shield(!connected.is_empty())), true);
        }
    }

    /// Returns true when the app should quit.
    fn on_menu(&mut self, target: &Target, id: &str) -> bool {
        let (action, vpn_id) = id.split_once(':').unwrap_or((id, ""));
        let vpn_id = vpn_id.to_string();
        match action {
            "vpn" => self.connect(target, vpn_id),
            "disconnect" => self.disconnect_all(),
            "add" => self.open_form(target, None),
            "edit" => self.open_form(target, self.vpn(&vpn_id).cloned()),
            "forget" => {
                let name = self.vpn_name(&vpn_id);
                let what = if self.vpn(&vpn_id).is_some_and(|v| v.sso) { "Microsoft login" } else { "password" };
                if confirm(&format!("Forget the saved {what} for {name}?"), "Forget") {
                    self.forget_login(target, &vpn_id);
                }
            }
            "remove" => {
                let name = self.vpn_name(&vpn_id);
                if confirm(&format!("Remove the VPN “{name}”?"), "Remove") {
                    self.disconnect(&vpn_id);
                    self.forget_login(target, &vpn_id);
                    self.auth.remove(&vpn_id);
                    self.vpns.retain(|v| v.id != vpn_id);
                    self.save_vpns();
                    if self.form.as_ref().is_some_and(|f| f.2.as_deref() == Some(vpn_id.as_str())) {
                        self.form = None;
                    }
                }
            }
            "log" => {
                let path = config::data_dir().join("fortibar.log");
                let _ = std::fs::write(&path, self.log_text());
                platform::open_text(&path);
            }
            "login" => platform::set_launch_at_login(!platform::launch_at_login()),
            // Turning it off leaves what's connected; it applies from the next connect.
            "several" => set_several_wanted(!several_wanted()),
            "notifications" => {
                // macOS is blocking them: only System Settings can turn them
                // back on, so open it rather than just ticking the box.
                if platform::notifications_denied() {
                    set_notifications_wanted(true);
                    platform::open_notification_settings();
                } else {
                    set_notifications_wanted(!notifications_wanted());
                }
            }
            "quit" => {
                control::stop();
                // Stop them all first, so they shut down side by side.
                for c in self.conns.values() {
                    if let Some(t) = &c.tunnel {
                        t.stop();
                    }
                }
                for c in self.conns.values() {
                    if let Some(t) = &c.tunnel {
                        t.wait_exit(Duration::from_secs(8));
                    }
                }
                return true;
            }
            _ => {}
        }
        self.refresh();
        false
    }

    /// Every VPN's log, each under its name.
    fn log_text(&self) -> String {
        let mut parts = Vec::new();
        for v in &self.vpns {
            if let Some(log) = self.logs.get(&v.id).filter(|l| !l.is_empty()) {
                let lines: Vec<&str> = log.iter().map(String::as_str).collect();
                parts.push(format!("===== {} =====\n{}", v.name, lines.join("\n")));
            }
        }
        parts.join("\n\n")
    }

    // ---- connect / disconnect -------------------------------------------

    /// Connects `id` alongside any VPNs already up, or turns it off if it's
    /// already up or coming up (the menu item toggles).
    fn connect(&mut self, target: &Target, id: String) {
        match self.phase(&id) {
            // Clicking a VPN that's waiting to reconnect cancels that.
            Some(Phase::Reconnecting) => {
                self.conns.remove(&id);
                return;
            }
            Some(Phase::Connected | Phase::Connecting) => return self.disconnect(&id),
            Some(Phase::SigningIn) => {
                // Anything the user starts replaces an automatic reconnect.
                self.stop_reconnecting(&id);
                if let Some((w, _)) = self.login.get(&id) {
                    w.set_focus();
                } else if let Some(a) = self.auth.get(&id) {
                    a.window.set_visible(true);
                    a.window.set_focus();
                }
                return;
            }
            // Still coming down: bring it back up once it has.
            Some(Phase::Disconnecting) => {
                self.conn(&id).restart = true;
                return;
            }
            None => {}
        }
        if several_wanted() {
            self.warn_full_tunnel(&id);
        } else {
            // One VPN at a time: switching to this one takes the others down.
            for other in self.conn_ids().into_iter().filter(|o| *o != id) {
                self.disconnect(&other);
            }
        }
        self.start_auth(target, &id);
    }

    /// Warns (without stopping anything) when `id` is about to be up together
    /// with another VPN and one of them is known to send all traffic through
    /// its tunnel: they'd fight over the default route.
    fn warn_full_tunnel(&mut self, id: &str) {
        let others: Vec<&Vpn> = self.vpns.iter().filter(|v| v.id != id && self.conns.contains_key(&v.id)).collect();
        let Some(vpn) = self.vpn(id) else { return };
        let full = if vpn.full_tunnel { others.first().copied().map(|o| (vpn, o)) } else { None }
            .or_else(|| others.iter().find(|o| o.full_tunnel).map(|o| (*o, vpn)));
        let Some((full, other)) = full else { return };
        let text = format!(
            "{} sends all traffic through its tunnel, so {} may not work while both are connected.",
            full.name, other.name
        );
        notify("These VPNs may not work together", &text);
        self.push_log(id, format!("FortiBar: {text}"));
    }

    fn disconnect(&mut self, id: &str) {
        let Some(c) = self.conns.get_mut(id) else { return };
        c.restart = false;
        c.reconnecting = false;
        c.retries = 0;
        if let Some(t) = &c.tunnel {
            c.phase = Phase::Disconnecting;
            t.stop();
            return;
        }
        // Signing in or waiting to reconnect: nothing is running yet.
        if c.phase == Phase::SigningIn {
            if let Some(a) = self.auth.get(id) {
                a.window.set_visible(false);
            }
            self.login.remove(id);
        }
        self.conns.remove(id);
    }

    fn disconnect_all(&mut self) {
        for id in self.conns.keys().cloned().collect::<Vec<_>>() {
            self.disconnect(&id);
        }
    }

    /// The password window was closed or cancelled.
    fn cancel_login(&mut self, id: &str) {
        if self.login.remove(id).is_some() && self.phase(id) == Some(Phase::SigningIn) {
            self.conns.remove(id);
            self.refresh();
        }
    }

    fn start_auth(&mut self, target: &Target, id: &str) {
        self.start_auth_with(target, id, None);
    }

    /// Ends automatic reconnecting for `id`; any attempt already scheduled
    /// is ignored when it comes due.
    fn stop_reconnecting(&mut self, id: &str) {
        if let Some(c) = self.conns.get_mut(id) {
            c.reconnecting = false;
            c.retries = 0;
            c.reconnect_token = 0;
        }
    }

    fn set_error(&mut self, id: &str, text: String) {
        self.errors.insert(id.to_string(), text);
        self.last_error_vpn = Some(id.to_string());
    }

    /// The tunnel to `id` dropped, or an automatic attempt to bring it back
    /// failed: wait, then try again, or give up after MAX_RECONNECTS.
    fn schedule_reconnect(&mut self, id: &str) {
        let name = self.vpn_name(id);
        let token = self.next_seq();
        let c = self.conn(id);
        if c.retries >= MAX_RECONNECTS {
            let tries = c.retries;
            self.conns.remove(id);
            self.set_error(id, format!("Couldn't reconnect to {name} after {tries} attempts."));
            notify("Couldn't reconnect the VPN", &name);
            return;
        }
        let delay = RECONNECT_DELAYS[(c.retries as usize).min(RECONNECT_DELAYS.len() - 1)];
        if c.retries == 0 {
            notify("VPN connection dropped – reconnecting", &name);
        }
        c.retries += 1;
        c.reconnect_token = token;
        c.reconnecting = false;
        c.phase = Phase::Reconnecting;
        let attempt = c.retries;
        self.push_log(id, format!("FortiBar: reconnecting in {delay}s (attempt {attempt} of {MAX_RECONNECTS})"));
        self.later(Duration::from_secs(delay), UserEvent::Reconnect(id.to_string(), token));
    }

    fn on_reconnect(&mut self, target: &Target, id: String, token: u64) {
        let due = self.conns.get(&id).is_some_and(|c| c.phase == Phase::Reconnecting && c.reconnect_token == token);
        if !due {
            return;
        }
        // Turned off in Edit VPN while waiting.
        if !self.vpn(&id).is_some_and(|v| v.auto_reconnect) {
            self.conns.remove(&id);
            return self.refresh();
        }
        self.conn(&id).reconnecting = true;
        let last_error = self.errors.get(&id).cloned();
        self.start_auth(target, &id);
        // Keep saying why we're reconnecting until it's back up.
        if let (false, Some(e)) = (self.errors.contains_key(&id), last_error) {
            self.errors.insert(id.clone(), e);
        }
        self.refresh();
    }

    fn push_log(&mut self, id: &str, line: String) {
        let log = self.logs.entry(id.to_string()).or_default();
        log.push_back(line);
        if log.len() > control::MAX_LOG_LINES {
            log.pop_front();
        }
    }

    /// `retry` carries the credentials of a password tunnel being restarted
    /// (after trusting its certificate), so the user isn't asked again.
    fn start_auth_with(&mut self, target: &Target, id: &str, retry: Option<PasswordLogin>) {
        let Some(vpn) = self.vpn(id).cloned() else {
            self.conns.remove(id);
            return;
        };
        self.errors.remove(id);
        if vpn.sso {
            self.conn(id).saml_retried = false;
            return self.start_saml(target, &vpn);
        }
        self.conn(id).phase = Phase::SigningIn;
        let saved = || {
            let password = (!vpn.username.is_empty() && vpn.save_login).then(|| vpn.saved_password()).flatten()?;
            Some(PasswordLogin { username: vpn.username.clone(), password, typed: false })
        };
        match retry.or_else(saved) {
            Some(login) => self.start_tunnel(&vpn, Auth::Password {
                username: login.username.clone(),
                password: login.password.clone(),
            }, Some(login)),
            None => self.open_login(target, &vpn, ""),
        }
        self.refresh();
    }

    fn start_saml(&mut self, target: &Target, vpn: &Vpn) {
        let id = vpn.id.as_str();
        let attempt = self.next_seq();
        let c = self.conn(id);
        c.attempt = attempt;
        c.phase = Phase::SigningIn;
        self.ensure_auth_window(target, vpn);

        let webview = &self.auth[id].webview;
        // Drop any old session cookie so we only pick up a fresh one.
        if let Ok(cookies) = webview.cookies() {
            for c in cookies.iter().filter(|c| c.name() == SESSION_COOKIE) {
                let _ = webview.delete_cookie(c);
            }
        }
        // redirect=1 makes FortiGate finish on 127.0.0.1:8020/?id=…, which we
        // intercept; gateways that just set the cookie are caught by polling.
        let _ = webview.load_url(&format!("{}/remote/saml/start?redirect=1", vpn.base_url()));

        self.later(Duration::from_millis(800), UserEvent::AuthCheck(id.to_string(), Some(attempt)));
        self.later(Duration::from_secs(4), UserEvent::AuthReveal(id.to_string(), attempt));
        self.refresh();
    }

    /// The gateway ended SSO sign-in without issuing a session cookie, e.g.
    /// because the Microsoft login (waiting for MFA) took longer than it
    /// allows. Microsoft is signed in by now, so a fresh start usually goes
    /// straight through; restart once, then give up.
    fn saml_failed(&mut self, target: &Target, id: &str) {
        let Some(vpn) = self.vpn(id).cloned() else { return };
        let c = self.conn(id);
        if !c.saml_retried {
            c.saml_retried = true;
            self.push_log(id, "FortiBar: the gateway didn't issue a session after sign-in; trying again".to_string());
            return self.start_saml(target, &vpn);
        }
        let auto = std::mem::take(&mut c.reconnecting);
        if let Some(a) = self.auth.get(id) {
            a.window.set_visible(false);
        }
        if auto {
            self.set_error(id, format!("The gateway didn't accept the sign-in to {}.", vpn.name));
            self.schedule_reconnect(id);
        } else {
            self.conns.remove(id);
            self.fail(
                id,
                &format!("Couldn't sign in to {}", vpn.name),
                "Microsoft sign-in finished, but the gateway didn't accept it. Try connecting again.",
            );
        }
        self.refresh();
    }

    fn ensure_auth_window(&mut self, target: &Target, vpn: &Vpn) {
        if self.auth.contains_key(&vpn.id) {
            return;
        }
        let window = WindowBuilder::new()
            .with_title(format!("Sign in – {}", vpn.name))
            .with_inner_size(LogicalSize::new(520.0, 680.0))
            .with_visible(false)
            .build(target)
            .expect("create sign-in window");
        center(&window);

        let nav_proxy = self.proxy.clone();
        let load_proxy = self.proxy.clone();
        let nav_id = vpn.id.clone();
        let load_id = vpn.id.clone();
        // Each VPN gets its own browser profile, so each keeps its own
        // Microsoft login even when several share one gateway.
        #[cfg(target_os = "macos")]
        let builder = WebViewBuilder::new().with_data_store_identifier(vpn.store_id());
        #[cfg(windows)]
        let mut context = WebContext::new(Some(vpn.profile_dir()));
        #[cfg(windows)]
        let builder = WebViewBuilder::new_with_web_context(&mut context);

        let webview = builder
            .with_navigation_handler(move |url| {
                if is_saml_callback(&url) {
                    // Sent even without an id, so a redirect the gateway sends
                    // when it rejects the sign-in isn't silently dropped.
                    let saml_id = query_param(&url, "id").unwrap_or_default();
                    let _ = nav_proxy.send_event(UserEvent::AuthSamlId(nav_id.clone(), saml_id));
                    return false;
                }
                // Sign-in pages are all HTTPS. Plain http (readable and
                // changeable by anyone on the network), file: and other
                // schemes are refused.
                url.starts_with("https://") || url.starts_with("about:")
            })
            .with_on_page_load_handler(move |event, _url| {
                if let PageLoadEvent::Finished = event {
                    let _ = load_proxy.send_event(UserEvent::AuthCheck(load_id.clone(), None));
                }
            })
            .build(&window)
            .expect("create sign-in webview");

        restore_session_cookies(vpn, &webview);
        self.auth.insert(
            vpn.id.clone(),
            AuthWindow {
                window,
                webview,
                #[cfg(windows)]
                _context: context,
            },
        );
    }

    fn forget_login(&mut self, target: &Target, id: &str) {
        let Some(vpn) = self.vpn(id).cloned() else { return };
        vpn.forget_password();
        if !vpn.sso && !self.auth.contains_key(id) && !vpn.cookie_file().exists() {
            return;
        }
        self.ensure_auth_window(target, &vpn);
        let _ = self.auth[id].webview.clear_all_browsing_data();
        let _ = std::fs::remove_file(vpn.cookie_file());
    }

    /// Returns the fresh FortiGate session cookie if sign-in has completed.
    fn find_session_cookie(&self, vpn: &Vpn) -> Option<String> {
        let webview = &self.auth.get(&vpn.id)?.webview;
        let cookies = webview.cookies().ok()?;
        let value = cookies
            .iter()
            .find(|c| {
                // Only the gateway's own cookie: a parent-domain one could
                // have been set by another host under that domain.
                let d = c.domain().unwrap_or("").trim_start_matches('.');
                c.name() == SESSION_COOKIE && !c.value().is_empty() && vpn.host.eq_ignore_ascii_case(d)
            })?
            .value()
            .to_string();
        save_session_cookies(vpn, &cookies);
        Some(value)
    }

    fn start_tunnel(&mut self, vpn: &Vpn, auth: Auth, password_login: Option<PasswordLogin>) {
        let id = vpn.id.as_str();
        if !config::tunnel_program().exists() {
            self.conns.remove(id);
            #[cfg(target_os = "macos")]
            self.fail(id, "FortiBar isn't set up yet", "Run ./setup.sh in the FortiBar project folder once, then try again.");
            #[cfg(windows)]
            self.fail(
                id,
                "openconnect is missing",
                "The openconnect folder should sit next to FortiBar.exe. Re-extract the FortiBar zip.",
            );
            return;
        }
        let session = self.next_seq();
        let c = self.conn(id);
        c.pending_cert = None;
        c.sudo_failed = false;
        c.auth_failed = false;
        c.password_login = password_login;
        // Keep the log across automatic reconnects, so it still shows why
        // the tunnel dropped.
        let keep_log = c.reconnecting;
        if !keep_log {
            self.logs.remove(id);
        }
        let mut other_hosts: Vec<String> = self
            .vpns
            .iter()
            .filter(|v| v.id != vpn.id && !v.host.eq_ignore_ascii_case(&vpn.host))
            .map(|v| v.host.to_ascii_lowercase())
            .filter(|h| h.parse::<std::net::Ipv4Addr>().is_err())
            .collect();
        other_hosts.sort();
        other_hosts.dedup();
        match Tunnel::start(vpn, &auth, &other_hosts, session, self.proxy.clone()) {
            Ok(t) => {
                let c = self.conn(id);
                c.tunnel = Some(t);
                c.phase = Phase::Connecting;
            }
            Err(e) => {
                self.conns.remove(id);
                self.fail(id, "Couldn't start the VPN", &e.to_string());
            }
        }
    }

    // ---- events -----------------------------------------------------------

    /// Whether `id` is still signing in with SSO attempt `attempt`.
    fn signing_in(&self, id: &str, attempt: Option<u64>) -> bool {
        self.conns
            .get(id)
            .is_some_and(|c| c.phase == Phase::SigningIn && attempt.is_none_or(|a| a == c.attempt))
    }

    fn on_event(&mut self, target: &Target, event: UserEvent) {
        match event {
            UserEvent::Menu(_) => {}
            UserEvent::AuthCheck(id, attempt) => {
                if !self.signing_in(&id, attempt) {
                    return;
                }
                let Some(vpn) = self.vpn(&id).cloned() else { return };
                if let Some(cookie) = self.find_session_cookie(&vpn) {
                    self.auth[&id].window.set_visible(false);
                    self.start_tunnel(&vpn, Auth::Cookie(cookie), None);
                    self.refresh();
                } else if let Some(a) = attempt {
                    self.later(Duration::from_millis(800), UserEvent::AuthCheck(id, Some(a)));
                }
            }
            UserEvent::AuthSamlId(id, saml_id) => {
                let Some(vpn) = self.vpn(&id).filter(|_| self.signing_in(&id, None)).cloned() else { return };
                let safe = saml_id.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
                if saml_id.is_empty() || !safe {
                    return self.saml_failed(target, &id);
                }
                // Exchanging the id sets SVPNCOOKIE in this profile; polling
                // picks it up, and AuthFailed fires if it never comes.
                let url = format!("{}/remote/saml/auth_id?id={saml_id}", vpn.base_url());
                let _ = self.auth[&id].webview.load_url(&url);
                let attempt = self.conns[&id].attempt;
                self.later(SAML_EXCHANGE_TIMEOUT, UserEvent::AuthFailed(id, attempt));
            }
            UserEvent::AuthFailed(id, attempt) => {
                if !self.signing_in(&id, Some(attempt)) {
                    return;
                }
                let Some(vpn) = self.vpn(&id).cloned() else { return };
                // One last look, in case it arrived since the last poll.
                if let Some(cookie) = self.find_session_cookie(&vpn) {
                    self.auth[&id].window.set_visible(false);
                    self.start_tunnel(&vpn, Auth::Cookie(cookie), None);
                    return self.refresh();
                }
                self.saml_failed(target, &id);
            }
            UserEvent::AuthReveal(id, attempt) => {
                if self.signing_in(&id, Some(attempt)) {
                    if let Some(a) = self.auth.get(&id) {
                        a.window.set_visible(true);
                        a.window.set_focus();
                    }
                }
            }
            UserEvent::Form(body) => self.on_form(body),
            UserEvent::Login(id, body) => self.on_login(&id, body),
            UserEvent::TunnelLine(session, line) => self.on_tunnel_line(session, line),
            UserEvent::TunnelExited(session, code) => self.on_tunnel_exit(target, session, code),
            UserEvent::Reconnect(id, token) => self.on_reconnect(target, id, token),
            UserEvent::Control(command, reply) => {
                let _ = reply.send(self.on_control(target, command));
            }
            UserEvent::NotificationsChanged => self.refresh(),
        }
    }

    fn on_tunnel_line(&mut self, session: u64, line: String) {
        let Some(id) = self.session_vpn(session) else { return };
        // openfortivpn / openconnect respectively.
        if (line.contains("Tunnel is up and running") || line.contains("Configured as "))
            && self.phase(&id) == Some(Phase::Connecting)
        {
            let name = self.vpn_name(&id);
            let vpn = self.vpn(&id).cloned();
            let proxy = self.proxy.clone();
            let c = self.conn(&id);
            // A typed password just proved right; keep it if asked to.
            if let (Some(login), Some(vpn)) = (c.password_login.take(), &vpn) {
                if login.typed && vpn.save_login {
                    vpn.save_password(&login.password);
                }
            }
            match std::mem::take(&mut c.reconnecting) {
                true => notify("VPN reconnected", &name),
                false => notify("VPN connected", &name),
            }
            c.connected_at = Some(Instant::now());
            c.phase = Phase::Connected;
            let host = vpn.map(|v| v.keepalive_host).unwrap_or_default();
            if let (false, Some(t)) = (host.is_empty(), &c.tunnel) {
                t.keep_alive(host, proxy);
            }
            self.errors.remove(&id);
            self.refresh();
        }
        self.on_route_line(&id, &line);
        let c = self.conn(&id);
        if line.contains("a password is required") || line.contains("a terminal is required") {
            c.sudo_failed = true;
        }
        // openfortivpn / openconnect when the gateway refuses the credentials.
        if line.contains("Could not authenticate to gateway") || line.contains("Invalid credentials") {
            c.auth_failed = true;
        }
        // Both tools print the flag to add when the gateway certificate isn't
        // trusted: openfortivpn --trusted-cert <hex>, openconnect --servercert <pin>.
        let suggestion = line.split("--trusted-cert").nth(1).or_else(|| line.split("--servercert").nth(1));
        if let Some(rest) = suggestion {
            let digest = rest.trim_start_matches([' ', '=']).split_whitespace().next().unwrap_or("");
            if config::valid_cert(digest) {
                c.pending_cert = Some(digest.to_string());
            }
        }
        self.push_log(&id, line);
    }

    /// The helper's "Routes: …" lines (macOS): whether the VPN is full tunnel,
    /// and pushed routes another VPN or network already has.
    fn on_route_line(&mut self, id: &str, line: &str) {
        let Some(rest) = line.strip_prefix("Routes: ") else { return };
        let full = rest.starts_with("full tunnel");
        if full || rest.starts_with("split tunnel") {
            let Some(vpn) = self.vpns.iter_mut().find(|v| v.id == id) else { return };
            if vpn.full_tunnel == full {
                return;
            }
            vpn.full_tunnel = full;
            self.save_vpns();
            // Newly found out: connect only warned if it already knew.
            if full {
                self.warn_full_tunnel(id);
            }
            return;
        }
        let Some(gateway) = route_clash(rest) else { return };
        if std::mem::replace(&mut self.conn(id).routes_warned, true) {
            return;
        }
        let other = self
            .vpns
            .iter()
            .find(|v| v.id != id && self.conns.contains_key(&v.id) && v.host_port() == gateway)
            .map_or_else(|| "another VPN or your network".to_string(), |v| v.name.clone());
        notify(
            &format!("Part of {} is unreachable", self.vpn_name(id)),
            &format!("{other} already routes some of its addresses. Show Log lists them."),
        );
    }

    fn on_tunnel_exit(&mut self, target: &Target, session: u64, code: Option<i32>) {
        let Some(id) = self.session_vpn(session) else { return };
        let mut c = self.conns.remove(&id).unwrap();
        let name = self.vpn_name(&id);
        let password_vpn = self.vpn(&id).filter(|v| !v.sso).cloned();
        // Set when this tunnel was itself an automatic reconnect attempt.
        let auto_attempt = c.reconnecting;
        let auto_reconnect = self.vpn(&id).is_some_and(|v| v.auto_reconnect);
        let uptime = c.connected_at.take().map(|t| t.elapsed());

        // Only offer to trust the certificate if the user is still waiting
        // for this VPN, not after they disconnected.
        if let (Some(digest), Phase::Connecting) = (c.pending_cert.take(), c.phase) {
            let pinned = self.vpn(&id).map(|v| v.trusted_cert.clone()).unwrap_or_default();
            let os = if cfg!(windows) { "Windows" } else { "macOS" };
            // A pinned certificate that changed is what someone intercepting
            // the connection would cause, so it gets a warning, not the usual question.
            let trusted = if !pinned.is_empty() && !pinned.eq_ignore_ascii_case(&digest) {
                confirm_risky(
                    &format!(
                        "WARNING: the certificate for {name} has changed.\n\n\
                         Someone may be intercepting your connection, for example on public Wi-Fi. \
                         Only trust the new certificate if your IT team told you it changed.\n\n\
                         Trusted before: {pinned}\nPresented now: {digest}"
                    ),
                    "Trust New Certificate",
                )
            } else {
                confirm(
                    &format!(
                        "The certificate for {name} isn't trusted by {os}.\n\nSHA-256: {digest}\n\nTrust it for this VPN?"
                    ),
                    "Trust",
                )
            };
            if trusted {
                if let Some(v) = self.vpns.iter_mut().find(|v| v.id == id) {
                    v.trusted_cert = digest;
                }
                self.save_vpns();
                self.start_auth_with(target, &id, c.password_login.take());
            } else {
                self.set_error(&id, format!("The certificate for {name} wasn't trusted."));
            }
        } else if let (true, Phase::Connecting, Some(vpn)) = (c.auth_failed, c.phase, &password_vpn) {
            // Wrong password: drop any saved one and ask again.
            vpn.forget_password();
            self.conns.insert(id.clone(), Conn::new(Phase::SigningIn));
            self.set_error(&id, "The gateway rejected the username or password.".to_string());
            self.open_login(target, vpn, "The gateway rejected the username or password.");
        } else {
            // Carried over when it's going to try again by itself.
            let retry = |retries: u32| Conn { retries, ..Conn::new(Phase::Reconnecting) };
            match c.phase {
                Phase::Disconnecting => match c.restart {
                    true => self.start_auth(target, &id),
                    false => notify("VPN disconnected", &name),
                },
                Phase::Connected => {
                    self.set_error(&id, format!("The connection to {name} dropped."));
                    if !auto_reconnect {
                        notify("VPN connection dropped", &name);
                    } else {
                        // Up for a while: a fresh drop, not the same one again.
                        let stable = uptime.is_some_and(|u| u >= STABLE_AFTER);
                        self.conns.insert(id.clone(), retry(if stable { 0 } else { c.retries }));
                        self.schedule_reconnect(&id);
                    }
                }
                _ if c.sudo_failed => self.fail(
                    &id,
                    "FortiBar needs setup",
                    "sudo asked for a password. Run ./setup.sh in the FortiBar project folder to install the helper rule.",
                ),
                // An automatic attempt failed (e.g. the network isn't back
                // yet): try again later instead of showing an alert.
                _ if auto_attempt && auto_reconnect => {
                    self.conns.insert(id.clone(), retry(c.retries));
                    self.schedule_reconnect(&id);
                }
                _ => {
                    let log: Vec<&str> =
                        self.logs.get(&id).map(|l| l.iter().map(String::as_str).collect()).unwrap_or_default();
                    let errors: Vec<&str> =
                        log.iter().copied().filter(|l| l.starts_with("ERROR") || l.contains("rror")).collect();
                    let tail: Vec<&str> = if errors.is_empty() {
                        log.iter().rev().take(6).rev().copied().collect()
                    } else {
                        errors.into_iter().rev().take(6).rev().collect()
                    };
                    let code = code.map_or("signal".to_string(), |c| c.to_string());
                    let tail = tail.join("\n");
                    self.fail(&id, &format!("Couldn't connect to {name} (exit {code})"), &tail);
                }
            }
        }
        self.refresh();
    }

    // ---- add / edit form ------------------------------------------------

    fn open_form(&mut self, target: &Target, vpn: Option<Vpn>) {
        if let Some((w, ..)) = &self.form {
            w.set_focus();
            return;
        }
        let title = if vpn.is_some() { "Edit VPN Connection" } else { "New VPN Connection" };
        let editing = vpn.as_ref().map(|v| v.id.clone());
        let window = WindowBuilder::new()
            .with_title(title)
            .with_inner_size(LogicalSize::new(640.0, 800.0))
            .with_resizable(false)
            .build(target)
            .expect("create form window");
        center(&window);

        let init = format!("window.__VPN = {};", serde_json::to_string(&vpn).unwrap());
        let proxy = self.proxy.clone();
        let webview = WebViewBuilder::new()
            .with_initialization_script(&init)
            .with_html(include_str!("form.html"))
            .with_ipc_handler(move |req| {
                let _ = proxy.send_event(UserEvent::Form(req.body().clone()));
            })
            .build(&window)
            .expect("create form webview");
        window.set_focus();
        self.form = Some((window, webview, editing));
    }

    fn on_form(&mut self, body: String) {
        // A second Save queued before the first closed the form would
        // otherwise add the VPN twice.
        let Some((_, _, editing)) = &self.form else { return };
        let editing = editing.clone();
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(&body) else { return };
        let s = |k: &str| msg[k].as_str().unwrap_or("").trim().to_string();
        if s("action") != "save" {
            self.form = None;
            return;
        }
        let show_error = |text: &str| {
            if let Some((_, wv, _)) = &self.form {
                let _ = wv.evaluate_script(&format!("showError({})", serde_json::to_string(text).unwrap()));
            }
        };

        let name = s("name");
        if name.is_empty() {
            return show_error("Enter a connection name.");
        }
        let Some((host, gw_port)) = config::parse_gateway(&s("gateway")) else {
            return show_error("Enter a valid gateway, e.g. vpn.example.com or vpn.example.com:10443");
        };
        let port = match msg["port"].as_u64() {
            Some(p) if (1..=65535).contains(&p) => p as u16,
            Some(_) => return show_error("Port must be between 1 and 65535."),
            None => gw_port.unwrap_or(443),
        };
        let mut trusted_cert = s("trusted_cert");
        if !trusted_cert.starts_with("pin-sha256:") {
            trusted_cert.make_ascii_lowercase();
        }
        if !trusted_cert.is_empty() && !config::valid_cert(&trusted_cert) {
            return show_error("Trusted cert must be a 64-character SHA-256 hex digest.");
        }

        let sso = msg["sso"].as_bool().unwrap_or(true);
        let save_login = msg["save_login"].as_bool().unwrap_or(false);
        let username = s("username");
        if !sso && save_login && username.is_empty() {
            return show_error("Enter a username, or choose Prompt on login.");
        }
        if !username.is_empty() && !config::valid_username(&username) {
            return show_error("The username must be at most 64 characters.");
        }

        let Some(dns_domains) = config::parse_dns_domains(&s("dns_domains")) else {
            return show_error("DNS domains must be domain names like corp.example.com, separated by commas (at most 16).");
        };
        let Some(keepalive_host) = config::parse_keepalive_host(&s("keepalive_host")) else {
            return show_error("The keep-alive host must be an IP address or hostname, e.g. 10.1.2.3.");
        };

        let mut vpn = Vpn {
            id: editing.unwrap_or_else(config::new_id),
            name,
            description: s("description"),
            host,
            port,
            trusted_cert,
            sso,
            username,
            save_login,
            dns_domains,
            keepalive_host,
            auto_reconnect: msg["auto_reconnect"].as_bool().unwrap_or(false),
            full_tunnel: false,
        };
        match self.vpns.iter_mut().find(|v| v.id == vpn.id) {
            Some(existing) => {
                // Learned from the gateway, not set in the form; a different
                // gateway has to show it again.
                if existing.host == vpn.host && existing.port == vpn.port {
                    vpn.full_tunnel = existing.full_tunnel;
                }
                // A saved password belongs to the old account / gateway.
                if vpn.sso
                    || !vpn.save_login
                    || existing.username != vpn.username
                    || existing.host != vpn.host
                    || existing.port != vpn.port
                    || existing.trusted_cert != vpn.trusted_cert
                {
                    existing.forget_password();
                }
                *existing = vpn;
            }
            None => self.vpns.push(vpn),
        }
        self.save_vpns();
        self.form = None;
        self.refresh();
    }
}

impl App {
    // ---- password prompt ------------------------------------------------

    fn open_login(&mut self, target: &Target, vpn: &Vpn, error: &str) {
        self.login.remove(&vpn.id);
        let window = WindowBuilder::new()
            .with_title(format!("Connect – {}", vpn.name))
            .with_inner_size(LogicalSize::new(440.0, 280.0))
            .with_resizable(false)
            .build(target)
            .expect("create login window");
        center(&window);

        let init = format!(
            "window.__LOGIN = {};",
            serde_json::json!({ "name": vpn.name, "username": vpn.username, "save": vpn.save_login, "error": error })
        );
        let proxy = self.proxy.clone();
        let id = vpn.id.clone();
        let webview = WebViewBuilder::new()
            .with_initialization_script(&init)
            .with_html(include_str!("login.html"))
            .with_ipc_handler(move |req| {
                let _ = proxy.send_event(UserEvent::Login(id.clone(), req.body().clone()));
            })
            .build(&window)
            .expect("create login webview");
        window.set_focus();
        self.login.insert(vpn.id.clone(), (window, webview));
    }

    fn on_login(&mut self, id: &str, body: String) {
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(&body) else { return };
        if msg["action"].as_str() != Some("connect") {
            return self.cancel_login(id);
        }
        let Some((_, webview)) = self.login.get(id) else { return };
        let show_error = |text: &str| {
            let _ = webview.evaluate_script(&format!("showError({})", serde_json::to_string(text).unwrap()));
        };
        let username = msg["username"].as_str().unwrap_or("").trim().to_string();
        let password = msg["password"].as_str().unwrap_or("").to_string();
        if !config::valid_username(&username) {
            return show_error("Enter a username (at most 64 characters).");
        }
        if !config::valid_password(&password) {
            return show_error("Enter a password (at most 256 characters).");
        }
        self.login.remove(id);
        if self.phase(id) != Some(Phase::SigningIn) {
            return;
        }

        // Remember a changed username; a password saved for the old one is stale.
        let Some(vpn) = self.vpns.iter_mut().find(|v| v.id == id) else { return };
        if vpn.username != username {
            vpn.forget_password();
            vpn.username = username.clone();
            self.save_vpns();
        }
        let vpn = self.vpn(id).cloned().unwrap();
        let auth = Auth::Password { username: username.clone(), password: password.clone() };
        self.start_tunnel(&vpn, auth, Some(PasswordLogin { username, password, typed: true }));
        self.refresh();
    }
}

impl App {
    // ---- AI agents (MCP) ------------------------------------------------

    /// Shows an alert and keeps its text for get_status.
    fn fail(&mut self, id: &str, title: &str, message: &str) {
        self.set_error(id, format!("{title}: {message}"));
        alert(title, message);
    }

    /// A VPN by id or name (case-insensitive).
    fn find_vpn(&self, name: &str) -> Option<&Vpn> {
        self.vpn(name).or_else(|| self.vpns.iter().find(|v| v.name.eq_ignore_ascii_case(name)))
    }

    fn no_such_vpn(&self, name: &str) -> Value {
        let names: Vec<&str> = self.vpns.iter().map(|v| v.name.as_str()).collect();
        let error = match names.is_empty() {
            true => format!("There's no VPN called “{name}”. No VPNs are set up yet."),
            false => format!("There's no VPN called “{name}”. The VPNs are: {}.", names.join(", ")),
        };
        json!({ "error": error })
    }

    fn on_control(&mut self, target: &Target, command: Command) -> Value {
        match command {
            Command::Status => {}
            Command::Logs(n, name) => {
                let lines: Vec<String> = match name {
                    Some(name) => {
                        let Some(vpn) = self.find_vpn(&name) else { return self.no_such_vpn(&name) };
                        let log = self.logs.get(&vpn.id);
                        let skip = log.map_or(0, |l| l.len().saturating_sub(n));
                        log.into_iter().flatten().skip(skip).cloned().collect()
                    }
                    None => {
                        let all: Vec<String> = self.log_text().lines().map(String::from).collect();
                        let skip = all.len().saturating_sub(n);
                        all.into_iter().skip(skip).collect()
                    }
                };
                return json!({ "lines": lines, "status": self.status_json() });
            }
            Command::Connect(name) => {
                let Some(vpn) = self.find_vpn(&name).cloned() else { return self.no_such_vpn(&name) };
                // Unlike the menu, asking again for a VPN that's already up
                // (or coming up) leaves it alone instead of toggling it off.
                // Other VPNs stay connected, unless Multiple VPNs at Once is
                // off.
                let active = self.phase(&vpn.id).is_some_and(|p| p != Phase::Disconnecting);
                if !active {
                    self.connect(target, vpn.id.clone());
                    self.refresh();
                }
                return json!({ "target": { "id": vpn.id, "name": vpn.name }, "status": self.status_json() });
            }
            Command::Disconnect(name) => {
                match name {
                    Some(name) => {
                        let Some(vpn) = self.find_vpn(&name).cloned() else { return self.no_such_vpn(&name) };
                        self.disconnect(&vpn.id);
                    }
                    None => self.disconnect_all(),
                }
                self.refresh();
            }
        }
        json!({ "status": self.status_json() })
    }

    fn state_name(phase: Option<Phase>) -> &'static str {
        match phase {
            None => "disconnected",
            Some(Phase::SigningIn) => "signing_in",
            Some(Phase::Connecting) => "connecting",
            Some(Phase::Connected) => "connected",
            Some(Phase::Disconnecting) => "disconnecting",
            Some(Phase::Reconnecting) => "reconnecting",
        }
    }

    /// A sign-in or password window is up and only the user can finish it.
    fn waiting_for_user(&self, id: &str) -> bool {
        self.phase(id) == Some(Phase::SigningIn)
            && (self.login.contains_key(id) || self.auth.get(id).is_some_and(|a| a.window.is_visible()))
    }

    fn status_json(&self) -> Value {
        let vpns: Vec<Value> = self
            .vpns
            .iter()
            .map(|v| {
                let c = self.conns.get(&v.id);
                json!({
                    "id": v.id,
                    "name": v.name,
                    "description": v.description,
                    "gateway": v.host_port(),
                    "login": if v.sso { "microsoft_sso" } else { "password" },
                    "keepalive_host": v.keepalive_host,
                    "auto_reconnect": v.auto_reconnect,
                    "state": Self::state_name(c.map(|c| c.phase)),
                    "waiting_for_user": self.waiting_for_user(&v.id),
                    "last_error": self.errors.get(&v.id),
                    // Automatic attempts so far while reconnecting.
                    "reconnect_attempt": c.filter(|c| c.reconnecting || c.phase == Phase::Reconnecting).map(|c| c.retries),
                })
            })
            .collect();
        let ids = self.conn_ids();
        let connected: Vec<Value> = ids
            .iter()
            .filter(|id| self.phase(id) == Some(Phase::Connected))
            .map(|id| json!({ "id": id, "name": self.vpn_name(id) }))
            .collect();
        // Overall: connected if any VPN is, otherwise whatever is in progress.
        let order = [Phase::Connected, Phase::SigningIn, Phase::Connecting, Phase::Reconnecting, Phase::Disconnecting];
        let overall = order.into_iter().find(|p| ids.iter().any(|id| self.phase(id) == Some(*p)));
        json!({
            "state": Self::state_name(overall),
            "connected": connected,
            "waiting_for_user": ids.iter().any(|id| self.waiting_for_user(id)),
            "last_error": self.last_error_vpn.as_ref().and_then(|id| self.errors.get(id)),
            // Multiple VPNs at Once: when false, connecting one disconnects the others.
            "multiple_vpns": several_wanted(),
            "vpns": vpns,
        })
    }
}

// ---- helpers -------------------------------------------------------------

/// Whether the user wants FortiBar's notifications (the Notifications menu
/// item). Off is recorded as a file in the data folder.
fn notifications_wanted() -> bool {
    !config::data_dir().join("notifications-off").exists()
}

fn set_notifications_wanted(on: bool) {
    let path = config::data_dir().join("notifications-off");
    if on {
        let _ = std::fs::remove_file(&path);
    } else {
        let _ = std::fs::write(&path, "");
    }
    platform::set_notifications_muted(!on);
}

/// Whether several VPNs may be connected together (the Multiple VPNs at Once
/// menu item, on by default). Off is recorded as a file in the data folder.
fn several_wanted() -> bool {
    !config::data_dir().join("one-vpn-at-a-time").exists()
}

fn set_several_wanted(on: bool) {
    let path = config::data_dir().join("one-vpn-at-a-time");
    if on {
        let _ = std::fs::remove_file(&path);
    } else {
        let _ = std::fs::write(&path, "");
    }
}

fn center(window: &Window) {
    if let Some(monitor) = window.current_monitor() {
        let scale = monitor.scale_factor();
        let screen = monitor.size().to_logical::<f64>(scale);
        let size = window.outer_size().to_logical::<f64>(scale);
        window.set_outer_position(LogicalPosition::new(
            (screen.width - size.width) / 2.0,
            (screen.height - size.height) / 3.0,
        ));
    }
}

/// A helper line (after "Routes: ") saying a pushed route is already taken:
/// Some(the other VPN's gateway), or Some("") when it isn't another FortiBar
/// VPN (another VPN client, or the local network).
fn route_clash(rest: &str) -> Option<&str> {
    if !rest.ends_with("so this VPN can't reach it") {
        return None;
    }
    // "10.1.0.0 already goes through another VPN (gateway vpn.example.com:443), so …"
    Some(rest.split("(gateway ").nth(1).and_then(|g| g.split(')').next()).unwrap_or(""))
}

/// Where FortiGate sends the browser once SAML sign-in is done:
/// http://127.0.0.1:8020/?id=… (or localhost). Matched exactly, so e.g.
/// http://127.0.0.1:80200/ or http://127.0.0.1:8020@other.host/ isn't.
fn is_saml_callback(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else { return false };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    matches!(authority, "127.0.0.1:8020" | "localhost:8020")
}

fn query_param(url: &str, key: &str) -> Option<String> {
    let query = url.split_once('?')?.1.split('#').next()?;
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == key && !v.is_empty()).then(|| v.to_string())
    })
}

/// Session-only cookies (e.g. Microsoft's ESTSAUTH when "Stay signed in" is
/// off) die with the app. Save them per VPN so a restart still logs in
/// silently. Persistent cookies are already kept by the WebKit profile.
/// They're live Microsoft sessions, so the file is encrypted (see seal.rs).
fn save_session_cookies(vpn: &Vpn, cookies: &[Cookie<'static>]) {
    let lines: Vec<String> = cookies
        .iter()
        .filter(|c| c.name() != SESSION_COOKIE && matches!(c.expires(), None | Some(Expiration::Session)))
        .map(|c| c.to_string())
        .collect();
    if lines.is_empty() {
        let _ = std::fs::remove_file(vpn.cookie_file());
        return;
    }
    seal::write(&vpn.cookie_file(), &lines.join("\n"));
}

fn restore_session_cookies(vpn: &Vpn, webview: &WebView) {
    let Some(text) = seal::read(&vpn.cookie_file()) else { return };
    for line in text.lines().filter(|l| !l.is_empty()) {
        if let Ok(c) = Cookie::parse(line.to_string()) {
            let _ = webview.set_cookie(&c);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_route_clashes() {
        let line = "10.1.0.0 already goes through another VPN (gateway vpn.example.com:443), so this VPN can't reach it";
        assert_eq!(route_clash(line), Some("vpn.example.com:443"));
        assert_eq!(route_clash("10.1.0.0 already goes through en0, so this VPN can't reach it"), Some(""));
        assert_eq!(route_clash("split tunnel, 3 routes"), None);
        assert_eq!(route_clash("10.1.0.0/16 moved here from ppp0 (this VPN connected later)"), None);
        assert_eq!(route_clash("10.1.0.0/16 now goes through ppp1"), None);
    }

    #[test]
    fn extracts_saml_id() {
        assert_eq!(query_param("http://127.0.0.1:8020/?id=abc123", "id").as_deref(), Some("abc123"));
        assert_eq!(query_param("http://127.0.0.1:8020/?x=1&id=Zz-9#frag", "id").as_deref(), Some("Zz-9"));
        assert_eq!(query_param("http://127.0.0.1:8020/", "id"), None);
    }

    #[test]
    fn matches_saml_callback_exactly() {
        assert!(is_saml_callback("http://127.0.0.1:8020/?id=abc"));
        assert!(is_saml_callback("http://localhost:8020/?id=abc"));
        assert!(is_saml_callback("http://127.0.0.1:8020?id=abc"));
        assert!(!is_saml_callback("http://127.0.0.1:80200/?id=abc"));
        assert!(!is_saml_callback("http://127.0.0.1:8020@evil.example/?id=abc"));
        assert!(!is_saml_callback("https://127.0.0.1:8020/?id=abc"));
    }

    #[test]
    fn session_cookie_round_trips() {
        let c = Cookie::build(("ESTSAUTH", "0.AXo-abc_123"))
            .domain(".login.microsoftonline.com")
            .path("/")
            .secure(true)
            .http_only(true)
            .same_site(wry::cookie::SameSite::None)
            .expires(Expiration::Session)
            .build();
        let parsed = Cookie::parse(c.to_string()).unwrap();
        assert_eq!(parsed.name(), "ESTSAUTH");
        assert_eq!(parsed.value(), "0.AXo-abc_123");
        assert_eq!(parsed.domain(), Some("login.microsoftonline.com"));
        assert_eq!(parsed.secure(), Some(true));
        assert_eq!(parsed.http_only(), Some(true));
        assert!(matches!(parsed.expires(), None | Some(Expiration::Session)));
    }
}
