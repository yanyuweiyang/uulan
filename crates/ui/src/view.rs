//! The main window: a title bar, a navigation panel, four pages (设备 / 本机 / 设置 / 关于) and a
//! status bar. Styled after Zed (One Light / One Dark, see theme.rs): quiet surfaces, thin
//! borders, settings as rows in bordered groups.

use crate::state::*;
use crate::theme;
use std::sync::Arc;
use gpui_kit::assets::IconName;
use gpui_kit::base::{h_flex, v_flex};
use gpui_kit::base::Disableable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, Icon, IndexPath, Sizable as _, Theme, TitleBar};
use gpui_kit::prelude::*;
use gpui_kit::*;
use uulan_core::config::{Appearance, CodecPref, HotkeyConfig, HotkeyMods, Quality, Resolution, FPS_CHOICES};
use uulan_core::discovery::Found;
use uulan_core::proto::{DisplayInfo, OS_WINDOWS};

type Choices = Vec<SharedString>;

const WINDOW_SIZE: (f32, f32) = (980., 700.);
const SIDEBAR_W: f32 = 184.;
const LABEL_W: f32 = 76.;

/// Kept for the preview tool: the themes now come from theme.rs.
pub fn apply_theme(cx: &mut App) {
    theme::init(cx);
    theme::apply(Appearance::System, cx);
}

pub fn open_main_window(state: &Entity<AppState>, cx: &mut App) {
    // Already open: bring it to the front.
    for w in cx.windows() {
        if let Some(h) = w.downcast::<gpui_kit::base::Root>() {
            let _ = h.update(cx, |_, window, _| window.activate_window());
            return;
        }
    }
    let bounds = Bounds::centered(None, size(px(WINDOW_SIZE.0), px(WINDOW_SIZE.1)), cx);
    let mut titlebar = TitleBar::title_bar_options();
    titlebar.title = Some("uulan 远程桌面".into());
    let base = TitleBar::window_options();
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(titlebar),
        window_min_size: Some(size(px(820.), px(560.))),
        ..base
    };
    let state = state.clone();
    let opened = gpui_kit::open_window(options, cx, move |window, cx| cx.new(|cx| MainView::new(state, window, cx)));
    if let Err(e) = opened {
        eprintln!("main window: {e:#}");
    }
}

pub struct MainView {
    state: Entity<AppState>,
    addr: Entity<InputState>,
    password: Entity<InputState>,
    custom_mbps: Entity<InputState>,
    resolution: Entity<SelectState<Choices>>,
    codec: Entity<SelectState<Choices>>,
    display: Entity<SelectState<Choices>>,
    /// Display ids behind the `display` choices.
    display_ids: Vec<u32>,
    show_host_password: bool,
    /// 自定义密码: the input, whether it is open, and why the last try was refused.
    host_pw: Entity<InputState>,
    qr_password: bool,
    confirm_p2p_reset: bool,
    p2p_settings_open: bool,
    relay_urls: Entity<InputState>,
    id_server: Entity<InputState>,
    et_open: bool,
    et_binary: Entity<InputState>,
    et_network: Entity<InputState>,
    et_secret: Entity<InputState>,
    et_peers: Entity<InputState>,
    et_ipv4: Entity<InputState>,
    editing_host_pw: bool,
    host_pw_error: Option<&'static str>,
    /// Inline MAC address editor on an offline SavedHost row.
    editing_mac: Option<(String, u16)>,
    mac_input: Entity<InputState>,
    mac_error: Option<&'static str>,
    /// Hotkey customization capture state (`slot` name, error message, focus handle).
    capturing_hotkey: Option<&'static str>,
    hotkey_error: Option<(&'static str, String)>,
    hotkey_focus: FocusHandle,
    /// The privacy screen's picture as the 设置 page shows it: None until read, then Some(None)
    /// for black. And why the last pick was refused.
    privacy_img: Option<Option<Arc<Image>>>,
    privacy_img_error: Option<String>,
    privacy_img_note: Option<String>,
    /// Why the folder just picked for received files can't be used.
    save_dir_error: Option<String>,
    /// Last synced values for SelectState controls so async probe / in-session changes stay in sync.
    seen_hevc: Option<bool>,
    seen_resolution: Resolution,
    seen_codec: CodecPref,
    seen_display_id: u32,
    /// We minimized this window for a session and should bring it back when it ends.
    minimized_for_session: bool,
    seen_epoch: u64,
    _subs: Vec<Subscription>,
}

fn res_choices() -> Choices {
    Resolution::ALL.iter().map(|r| SharedString::from(r.label())).collect()
}

fn codec_label(c: CodecPref, hevc: Option<bool>) -> String {
    match (c, hevc) {
        (CodecPref::Hevc, Some(false)) => "HEVC (H.265)（这台电脑不能解码）".into(),
        (CodecPref::Auto, _) => "自动（4K 用 HEVC，其余 H.264）".into(),
        _ => c.label().into(),
    }
}

fn display_label(d: &DisplayInfo) -> String {
    format!("{}  {}×{}{}", d.name, d.width, d.height, if d.main { "（主显示器）" } else { "" })
}

fn os_name(os: Option<u8>) -> &'static str {
    match os {
        Some(OS_WINDOWS) => "Windows",
        _ => "",
    }
}

impl MainView {
    pub fn new(state: Entity<AppState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let s = state.read(cx);
        let settings = s.cfg.settings.clone();
        let hevc = s.hevc;
        let seen_display_id = s.display_id;
        let res_ix = Resolution::ALL.iter().position(|r| *r == settings.resolution).unwrap_or(0);
        let codec_ix = CodecPref::ALL.iter().position(|c| *c == settings.codec).unwrap_or(0);
        let custom = settings.custom_mbps.to_string();

        let relays = s.cfg.host.p2p_relay_urls.join(", ");
        let server = s.cfg.host.p2p_id_server.clone();
        let et_cfg = s.cfg.easytier.clone();
        let relay_urls = cx.new(|cx| InputState::new(window, cx).placeholder("多个中继 URL 用逗号分隔").default_value(relays));
        let id_server = cx.new(|cx| InputState::new(window, cx).placeholder("短 ID 服务 URL（预留）").default_value(server));
        let et_binary = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("留空自动查找插件目录 / PATH")
                .default_value(et_cfg.binary_path)
        });
        let et_network = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("例如：uulan-mesh")
                .default_value(et_cfg.network_name)
        });
        let et_secret = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("共享密钥（DPAPI 加密保存）")
                .masked(true)
                .default_value(et_cfg.network_secret)
        });
        let et_peers = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("tcp://public.easytier.top:11010")
                .default_value(et_cfg.peers.join(", "))
        });
        let et_ipv4 = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("留空自动 DHCP，或填 10.126.126.2/24")
                .default_value(et_cfg.ipv4)
        });
        let addr = cx.new(|cx| InputState::new(window, cx).placeholder("IP、设备 ID 或 P2P 邀请链接"));
        let password = cx.new(|cx| InputState::new(window, cx).placeholder("被控端显示的密码").masked(true));
        let custom_mbps = cx.new(|cx| InputState::new(window, cx).default_value(custom));
        let host_pw = cx.new(|cx| InputState::new(window, cx).placeholder("4 到 32 个字符"));
        let mac_input = cx.new(|cx| InputState::new(window, cx).placeholder("AA:BB:CC:DD:EE:FF"));
        let resolution = cx.new(|cx| SelectState::new(res_choices(), Some(IndexPath::new(res_ix)), window, cx));
        let codec_items: Choices = CodecPref::ALL.iter().map(|c| codec_label(*c, hevc).into()).collect();
        let codec = cx.new(|cx| SelectState::new(codec_items, Some(IndexPath::new(codec_ix)), window, cx));
        let display = cx.new(|cx| SelectState::new(Choices::new(), None, window, cx));

        {
            // Without "留在托盘", closing the main window quits (stopping the host too).
            let state = state.clone();
            window.on_window_should_close(cx, move |_, cx| {
                if !state.read(cx).cfg.ui.close_to_tray {
                    state.update(cx, |s, cx| s.quit(cx));
                }
                true
            });
        }
        let mut subs = Vec::new();
        subs.push(cx.observe_in(&state, window, |this, _, window, cx| this.on_state(window, cx)));
        // The system switched light / dark.
        subs.push(cx.observe_window_appearance(window, |this, _, cx| {
            let a = this.state.read(cx).cfg.ui.appearance;
            if a == Appearance::System {
                theme::apply(a, cx);
            }
        }));
        subs.push(cx.subscribe_in(&addr, window, |this, _, ev: &InputEvent, window, cx| match ev {
            InputEvent::Change => this.target_changed(window, cx),
            InputEvent::PressEnter { .. } => this.connect(cx),
            _ => {}
        }));
        subs.push(cx.subscribe_in(&password, window, |this, _, ev: &InputEvent, _, cx| {
            if let InputEvent::PressEnter { .. } = ev {
                this.connect(cx);
            }
        }));
        subs.push(cx.subscribe_in(&host_pw, window, |this, _, ev: &InputEvent, _, cx| match ev {
            InputEvent::PressEnter { .. } => this.save_host_password(cx),
            InputEvent::Change if this.host_pw_error.is_some() => {
                this.host_pw_error = None;
                cx.notify();
            }
            _ => {}
        }));
        subs.push(cx.subscribe_in(&mac_input, window, |this, _, ev: &InputEvent, _, cx| match ev {
            InputEvent::PressEnter { .. } => this.save_mac(cx),
            InputEvent::Change if this.mac_error.is_some() => {
                this.mac_error = None;
                cx.notify();
            }
            _ => {}
        }));
        subs.push(cx.subscribe_in(&custom_mbps, window, |this, input, ev: &InputEvent, _, cx| {
            if let InputEvent::Change = ev {
                if let Ok(v) = input.read(cx).value().trim().parse::<u32>() {
                    this.state.update(cx, |s, cx| {
                        s.cfg.settings.custom_mbps = v.clamp(2, 400);
                        s.save();
                        cx.notify();
                    });
                }
            }
        }));
        subs.push(cx.subscribe_in(&resolution, window, |this, select, ev: &SelectEvent<Choices>, _, cx| {
            let SelectEvent::Confirm(Some(_)) = ev else { return };
            let ix = select.read(cx).selected_index(cx).map(|i| i.row);
            if let Some(&r) = ix.and_then(|i| Resolution::ALL.get(i)) {
                this.seen_resolution = r;
                this.state.update(cx, |s, cx| {
                    s.cfg.settings.resolution = r;
                    s.save();
                    cx.notify();
                });
            }
        }));
        subs.push(cx.subscribe_in(&codec, window, |this, select, ev: &SelectEvent<Choices>, _, cx| {
            let SelectEvent::Confirm(Some(_)) = ev else { return };
            let ix = select.read(cx).selected_index(cx).map(|i| i.row);
            if let Some(&c) = ix.and_then(|i| CodecPref::ALL.get(i)) {
                this.seen_codec = c;
                this.state.update(cx, |s, cx| {
                    s.cfg.settings.codec = c;
                    s.save();
                    cx.notify();
                });
            }
        }));
        subs.push(cx.subscribe_in(&display, window, |this, select, ev: &SelectEvent<Choices>, _, cx| {
            let SelectEvent::Confirm(Some(_)) = ev else { return };
            let ix = select.read(cx).selected_index(cx).map(|i| i.row);
            if let Some(id) = ix.and_then(|i| this.display_ids.get(i).copied()) {
                this.seen_display_id = id;
                this.state.update(cx, |s, cx| {
                    s.display_id = id;
                    cx.notify();
                });
            }
        }));

        let mut v = MainView {
            state,
            addr,
            password,
            custom_mbps,
            resolution,
            codec,
            display,
            display_ids: Vec::new(),
            show_host_password: false,
            qr_password: false,
            confirm_p2p_reset: false,
            p2p_settings_open: false,
            relay_urls,
            id_server,
            et_open: false,
            et_binary,
            et_network,
            et_secret,
            et_peers,
            et_ipv4,
            host_pw,
            editing_host_pw: false,
            editing_mac: None,
            mac_input,
            mac_error: None,
            capturing_hotkey: None,
            hotkey_error: None,
            hotkey_focus: cx.focus_handle(),
            privacy_img: None,
            privacy_img_error: None,
            privacy_img_note: None,
            save_dir_error: None,
            seen_hevc: hevc,
            seen_resolution: settings.resolution,
            seen_codec: settings.codec,
            seen_display_id,
            host_pw_error: None,
            minimized_for_session: false,
            seen_epoch: 0,
            _subs: subs,
        };
        // Preselect the most recent device.
        if let Some(h) = v.state.read(cx).cfg.hosts.first().cloned() {
            v.pick(&h.addr, h.port, window, cx);
        }
        v
    }

    /// 自定义密码: the input opens with the current password in it.
    pub fn edit_host_password(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pw = self.state.read(cx).cfg.host.password.clone();
        self.host_pw.update(cx, |i, cx| i.set_value(pw, window, cx));
        let focus = self.host_pw.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
        self.editing_host_pw = true;
        self.host_pw_error = None;
        cx.notify();
    }

    fn save_host_password(&mut self, cx: &mut Context<Self>) {
        let typed = self.host_pw.read(cx).value().to_string();
        match uulan_core::config::check_password(&typed) {
            Ok(pw) => {
                let pw = pw.to_string();
                self.editing_host_pw = false;
                self.host_pw_error = None;
                self.show_host_password = true;
                self.state.update(cx, |s, cx| s.host_set_password(&pw, cx));
            }
            Err(why) => {
                self.host_pw_error = Some(why);
                cx.notify();
            }
        }
    }

    fn edit_mac(&mut self, addr: &str, port: u16, cur: Option<&str>, window: &mut Window, cx: &mut Context<Self>) {
        let val = cur.unwrap_or("").to_string();
        self.mac_input.update(cx, |i, cx| i.set_value(val, window, cx));
        let focus = self.mac_input.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
        self.editing_mac = Some((addr.to_string(), port));
        self.mac_error = None;
        cx.notify();
    }

    fn save_mac(&mut self, cx: &mut Context<Self>) {
        let Some((addr, port)) = self.editing_mac.clone() else { return };
        let typed = self.mac_input.read(cx).value().trim().to_string();
        let mac = if typed.is_empty() {
            None
        } else if let Some(parsed) = uulan_core::wol::parse_mac(&typed) {
            Some(uulan_core::wol::format_mac(parsed))
        } else {
            self.mac_error = Some("MAC 格式不对（例如 AA:BB:CC:DD:EE:FF）");
            cx.notify();
            return;
        };
        self.editing_mac = None;
        self.mac_error = None;
        self.state.update(cx, |s, cx| {
            s.set_host_mac(&addr, port, mac);
            cx.notify();
        });
    }

    fn target(&self, cx: &App) -> Option<(String, u16)> {
        parse_target(&self.addr.read(cx).value())
    }

    /// Fills the connect form for a device.
    fn pick(&mut self, addr: &str, port: u16, window: &mut Window, cx: &mut Context<Self>) {
        let text = target_string(addr, port);
        let saved = self.state.read(cx).cfg.host(addr, port).cloned();
        self.addr.update(cx, |i, cx| i.set_value(text, window, cx));
        let pw = saved.as_ref().map(|h| h.password.clone()).unwrap_or_default();
        self.password.update(cx, |i, cx| i.set_value(pw, window, cx));
        self.state.update(cx, |s, cx| {
            s.display_id = saved.as_ref().map_or(0, |h| h.display_id);
            s.remember = saved.as_ref().map_or(true, |h| !h.password.is_empty());
            s.message = None;
            cx.notify();
        });
        self.target_changed(window, cx);
    }

    /// Rebuilds the display choices for the device in the address field.
    fn target_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let target = self.target(cx);
        let s = self.state.read(cx);
        let displays: Vec<DisplayInfo> =
            target.as_ref().and_then(|(a, p)| s.found_for(a, *p)).map(|f| f.displays.clone()).unwrap_or_default();
        let mut ids: Vec<u32> = displays.iter().map(|d| d.id).collect();
        if displays.len() >= 2 {
            ids.push(uulan_core::proto::ALL_DISPLAYS);
        }
        let mut current = s.display_id;
        if !displays.is_empty() && !ids.contains(&current) {
            current = displays.iter().find(|d| d.main).map_or(0, |d| d.id);
        }
        let ids_changed = ids != self.display_ids;
        if ids_changed {
            let mut items: Choices = displays.iter().map(|d| display_label(d).into()).collect();
            if displays.len() >= 2 {
                items.push("全部屏幕（并排总览）".into());
            }
            let ix = ids.iter().position(|i| *i == current).map(IndexPath::new);
            self.display.update(cx, |sel, cx| {
                sel.set_items(items, window, cx);
                sel.set_selected_index(ix, window, cx);
            });
            self.display_ids = ids;
            self.seen_display_id = current;
        } else if current != self.seen_display_id {
            let ix = self.display_ids.iter().position(|i| *i == current).map(IndexPath::new);
            self.display.update(cx, |sel, cx| {
                sel.set_selected_index(ix, window, cx);
            });
            self.seen_display_id = current;
        }
        if current != self.state.read(cx).display_id {
            self.state.update(cx, |s, _| s.display_id = current);
        }
        cx.notify();
    }

    fn on_state(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let s = self.state.read(cx);
        // One host on the LAN (possibly over several networks) and nothing typed yet: pick it.
        let auto = if s.running.is_none() && self.addr.read(cx).value().trim().is_empty() && !s.found.is_empty() {
            let f0 = &s.found[0];
            s.found.iter().all(|f| f.name == f0.name && f.port == f0.port).then(|| (f0.addr.to_string(), f0.port))
        } else {
            None
        };
        let epoch = s.session_epoch;
        let connected = s.running.as_ref().is_some_and(|r| r.connected());
        let hide = s.cfg.ui.hide_during_session;
        let hevc = s.hevc;
        let res = s.cfg.settings.resolution;
        let codec_pref = s.cfg.settings.codec;
        if let Some((a, p)) = auto {
            self.pick(&a, p, window, cx);
        } else {
            self.target_changed(window, cx);
        }
        if hevc != self.seen_hevc {
            self.seen_hevc = hevc;
            self.seen_codec = codec_pref;
            let items: Choices = CodecPref::ALL.iter().map(|c| codec_label(*c, hevc).into()).collect();
            let ix = CodecPref::ALL.iter().position(|c| *c == codec_pref).map(IndexPath::new);
            self.codec.update(cx, |sel, cx| {
                sel.set_items(items, window, cx);
                sel.set_selected_index(ix, window, cx);
            });
        } else if codec_pref != self.seen_codec {
            self.seen_codec = codec_pref;
            let ix = CodecPref::ALL.iter().position(|c| *c == codec_pref).map(IndexPath::new);
            self.codec.update(cx, |sel, cx| sel.set_selected_index(ix, window, cx));
        }
        if res != self.seen_resolution {
            self.seen_resolution = res;
            let ix = Resolution::ALL.iter().position(|r| *r == res).map(IndexPath::new);
            self.resolution.update(cx, |sel, cx| sel.set_selected_index(ix, window, cx));
        }
        if epoch != self.seen_epoch {
            self.seen_epoch = epoch;
            // Reload the preview in case the user changed the privacy picture from the session menu.
            self.privacy_img = None;
            if !connected {
                self.privacy_img_note = None;
            }
            if connected && hide && !self.minimized_for_session {
                self.minimized_for_session = true;
                window.minimize_window();
            } else if !connected && self.minimized_for_session {
                self.minimized_for_session = false;
                window.activate_window();
            }
        }
        cx.notify();
    }

    fn connect(&mut self, cx: &mut Context<Self>) {
        let target = self.addr.read(cx).value().to_string();
        let pw = self.password.read(cx).value().to_string();
        self.state.update(cx, |s, cx| {
            s.connect(&target, &pw, cx);
            cx.notify();
        });
    }

    // ---------------------------------------------------------------- layout

    fn set_appearance(&mut self, a: Appearance, cx: &mut Context<Self>) {
        self.state.update(cx, |s, cx| {
            s.cfg.ui.appearance = a;
            s.save();
            cx.notify();
        });
        theme::apply(a, cx);
    }

    fn title_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let s = self.state.read(cx);
        let a = s.cfg.ui.appearance;
        let (icon, next) = match a {
            Appearance::System => (IconName::SunMoon, Appearance::Light),
            Appearance::Light => (IconName::Sun, Appearance::Dark),
            Appearance::Dark => (IconName::Moon, Appearance::System),
        };
        TitleBar::new().child(
            h_flex()
                .w_full()
                .h_full()
                .justify_between()
                .pr_2()
                .child(
                    h_flex()
                        .gap_1p5()
                        .text_sm()
                        .child(div().font_weight(FontWeight::SEMIBOLD).child("uulan"))
                        .child(div().text_color(theme.muted_foreground).child("/"))
                        .child(div().text_color(theme.muted_foreground).child(page_name(s.page))),
                )
                .child(
                    // The title bar's middle is the window's drag area; on Windows GPUI reports it
                    // as the caption, so a press there enters the system's move loop, which eats
                    // the release and the button never gets its click. Occluding the drag area
                    // here makes the button ordinary client area.
                    div().occlude().child(
                        Button::new("appearance")
                            .icon(icon)
                            .ghost()
                            .xsmall()
                            .tooltip(format!("外观：{}（点击换成{}）", a.label(), next.label()))
                            .on_click(cx.listener(move |this, _, _, cx| this.set_appearance(next, cx))),
                    ),
                ),
        )
    }

    fn sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let page = self.state.read(cx).page;
        let host_warning = self.state.read(cx).host_warning().is_some();
        let theme = cx.theme().clone();
        let nav = |id: &'static str, icon: IconName, p: Page, cx: &mut Context<Self>| {
            let selected = page == p;
            h_flex()
                .id(id)
                .h(px(30.))
                .px_2()
                .gap_2()
                .rounded(px(5.))
                .cursor_pointer()
                .text_color(if selected { theme.foreground } else { theme.muted_foreground })
                .when(selected, |d| d.bg(theme.sidebar_accent))
                .when(!selected, |d| d.hover(|d| d.bg(theme.accent).text_color(theme.foreground)))
                .child(Icon::new(icon).small())
                .child(page_name(p))
                .when(p == Page::Host && host_warning, |d| {
                    d.child(div().flex_1()).child(Icon::new(IconName::TriangleAlert).small().text_color(theme.warning))
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.state.update(cx, |s, cx| {
                        s.page = p;
                        if p == Page::Settings {
                            s.refresh_autostart();
                        }
                        cx.notify();
                    });
                }))
        };
        v_flex()
            .w(px(SIDEBAR_W))
            .h_full()
            .flex_none()
            .bg(theme.sidebar)
            .border_r_1()
            .border_color(theme.sidebar_border)
            .p_2()
            .gap_0p5()
            .child(nav("nav-devices", IconName::Monitor, Page::Devices, cx))
            .child(nav("nav-host", IconName::ScreenShare, Page::Host, cx))
            .child(nav("nav-settings", IconName::Settings, Page::Settings, cx))
            .child(nav("nav-about", IconName::Info, Page::About, cx))
    }

    fn status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let s = self.state.read(cx);
        let host = if !s.host_supported() {
            None
        } else if let Some(p) = &s.host_peer {
            Some((theme.success, format!("被控中 · {}", p.split(" · ").next().unwrap_or(p))))
        } else if s.host_on {
            Some((theme.success, "允许被控 · 等待连接".to_string()))
        } else {
            Some((theme.muted_foreground.opacity(0.6), "未开启被控".to_string()))
        };
        // Clickable: it leads to 本机, where the warning says what to do.
        let warning = s.host_warning().map(|w| {
            h_flex()
                .id("status-warning")
                .gap_1p5()
                .cursor_pointer()
                .text_color(theme.warning)
                .child(Icon::new(IconName::TriangleAlert).xsmall())
                .child(w.short)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.state.update(cx, |s, cx| {
                        s.page = Page::Host;
                        cx.notify();
                    })
                }))
        });
        let session = s.running.as_ref().map(|r| {
            if r.connected() {
                (theme.success, format!("正在控制 {}", target_string(&r.addr, r.port)))
            } else {
                (theme.ring, format!("正在连接 {}…", target_string(&r.addr, r.port)))
            }
        });
        h_flex()
            .h(px(26.))
            .flex_none()
            .px_3()
            .gap_4()
            .bg(theme.status_bar)
            .border_t_1()
            .border_color(theme.status_bar_border)
            .text_size(px(12.))
            .text_color(theme.muted_foreground)
            .children(host.map(|(c, t)| status_item(c, t)))
            .children(warning)
            .children(session.map(|(c, t)| status_item(c, t)))
            .child(div().flex_1())
            .child(format!("v{}", app_version()))
    }

    fn devices_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let target = self.target(cx);
        let s = self.state.read(cx);
        let busy = s.running.is_some();
        let scanning = s.scanning;
        let found = s.found.clone();
        let waking_target = s.waking.as_ref().map(|w| (w.addr.clone(), w.port));
        let recent: Vec<_> = s
            .cfg
            .hosts
            .iter()
            .filter(|h| !s.found.iter().any(|f| f.addr.to_string() == h.addr && f.port == h.port))
            .cloned()
            .collect();

        let mut list = list_group(&theme);
        if found.is_empty() {
            list = list.child(
                div()
                    .px_3()
                    .py_2()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("正在搜索局域网里的设备…  请确认对方已打开 uulan 并允许被控，两台电脑在同一局域网。也可以在下面直接输入 IP 或设备 ID。"),
            );
        }
        for (i, f) in found.iter().enumerate() {
            let addr = f.addr.to_string();
            let selected = target.as_ref().is_some_and(|(a, p)| *a == addr && *p == f.port);
            list = list.child(self.device_row(("found", i), f, selected, cx));
        }
        let recent_list = (!recent.is_empty()).then(|| {
            let mut g = list_group(&theme);
            for (i, h) in recent.iter().enumerate() {
                let selected = target.as_ref().is_some_and(|(a, p)| *a == h.addr && *p == h.port);
                let title = if h.name.is_empty() { h.addr.clone() } else { h.name.clone() };
                let lan = uulan_core::target::Target::is_lan(&h.addr);
                let sub = match &h.mac {
                    _ if !lan => format!("{}  ·  远程设备 (P2P)", h.addr),
                    Some(m) => format!("{}  ·  {m}  ·  离线或未响应", target_string(&h.addr, h.port)),
                    None => format!("{}  ·  离线或未响应", target_string(&h.addr, h.port)),
                };
                let (a, p) = (h.addr.clone(), h.port);
                let (a2, p2) = (h.addr.clone(), h.port);
                let (a_wake, p_wake) = (h.addr.clone(), h.port);
                let (a_mac, p_mac, cur_mac) = (h.addr.clone(), h.port, h.mac.clone());
                let is_waking = waking_target.as_ref().is_some_and(|(wa, wp)| *wa == h.addr && *wp == h.port);
                let is_editing_mac = self.editing_mac.as_ref().is_some_and(|(ea, ep)| *ea == h.addr && *ep == h.port);
                let has_mac = h.mac.as_deref().and_then(uulan_core::wol::parse_mac).is_some();

                let mut row = list_row(("recent", i), selected, &theme)
                    .child(dot(theme.muted_foreground.opacity(0.5)))
                    .child(card_text(title, sub, os_name(h.os), false, &theme));
                if lan && has_mac {
                    row = row.child(
                        Button::new(("wake", i))
                            .label(if is_waking { "唤醒中" } else { "唤醒" })
                            .ghost()
                            .xsmall()
                            .loading(is_waking)
                            .disabled(busy)
                            .tooltip("发送 Wake-on-LAN 魔术包唤醒此设备")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let (a, p) = (a_wake.clone(), p_wake);
                                this.state.update(cx, |s, cx| s.wake_host(&a, p, None, cx));
                            })),
                    );
                }
                row = row
                    .when(lan, |row| row.child(
                        Button::new(("edit-mac", i))
                            .label("MAC")
                            .ghost()
                            .xsmall()
                            .tooltip("设置或修改 MAC 地址（用于局域网唤醒）")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.edit_mac(&a_mac, p_mac, cur_mac.as_deref(), window, cx);
                            })),
                    ))
                    .child(
                        Button::new(("forget", i))
                            .icon(IconName::X)
                            .ghost()
                            .xsmall()
                            .tooltip("从列表中删除")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let (a, p) = (a2.clone(), p2);
                                this.state.update(cx, |s, cx| {
                                    s.forget(&a, p);
                                    cx.notify();
                                });
                            })),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if this.state.read(cx).running.is_none() {
                            this.pick(&a, p, window, cx);
                        }
                    }));
                g = g.child(row);
                if is_editing_mac {
                    let mac_err = self.mac_error;
                    g = g.child(
                        v_flex()
                            .px_3()
                            .py_2()
                            .gap_1p5()
                            .bg(theme.list_hover)
                            .border_t_1()
                            .border_color(theme.border)
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(div().text_xs().text_color(theme.muted_foreground).child("MAC 地址"))
                                    .child(Input::new(&self.mac_input).w(px(190.)))
                                    .child(
                                        Button::new(("save-mac", i))
                                            .primary()
                                            .xsmall()
                                            .label("保存")
                                            .on_click(cx.listener(|this, _, _, cx| this.save_mac(cx))),
                                    )
                                    .child(
                                        Button::new(("cancel-mac", i))
                                            .ghost()
                                            .xsmall()
                                            .label("取消")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.editing_mac = None;
                                                this.mac_error = None;
                                                cx.notify();
                                            })),
                                    ),
                            )
                            .when_some(mac_err, |d, err| {
                                d.child(div().text_xs().text_color(theme.danger).child(err))
                            }),
                    );
                }
            }
            g
        });
        let header = page_header(
            "局域网设备",
            "同一局域网里打开了 uulan、允许被控的电脑会出现在这里",
            Some(
                Button::new("refresh")
                    .icon(IconName::RefreshCw)
                    .label(if scanning { "正在搜索" } else { "刷新" })
                    .ghost()
                    .small()
                    .loading(scanning)
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, _, cx| this.state.update(cx, |s, _| s.refresh())))
                    .into_any_element(),
            ),
            &theme,
        );
        v_flex()
            .gap_5()
            .child(v_flex().gap_3().child(header).child(list))
            .when_some(recent_list, |d, g| d.child(v_flex().gap_2().child(section("最近连接", &theme)).child(g)))
            .child(v_flex().gap_2().child(section("连接", &theme)).child(self.connect_form(cx)))
            .into_any_element()
    }

    fn device_row(&self, id: (&'static str, usize), f: &Found, selected: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let addr = f.addr.to_string();
        let shown = match (f.via, f.mac_via) {
            ("", "") => addr.clone(),
            (l, "") => format!("{addr}  ·  本机{l}"),
            ("", m) => format!("{addr}  ·  对方{m}"),
            (l, m) => format!("{addr}  ·  本机{l} → 对方{m}"),
        };
        let main = f.displays.iter().find(|d| d.main).or(f.displays.first());
        let sub = match main {
            Some(d) if f.displays.len() > 1 => format!("{shown}  ·  {}×{}  ·  {} 个显示器", d.width, d.height, f.displays.len()),
            Some(d) => format!("{shown}  ·  {}×{}", d.width, d.height),
            None => shown,
        };
        let port = f.port;
        list_row(id, selected, &theme)
            .child(dot(theme.success))
            .child(card_text(f.name.clone(), sub, os_name(Some(f.os)), true, &theme))
            .on_click(cx.listener(move |this, _, window, cx| {
                if this.state.read(cx).running.is_none() {
                    this.pick(&addr, port, window, cx);
                }
            }))
    }

    fn connect_form(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let s = self.state.read(cx);
        let theme = cx.theme().clone();
        let busy = s.running.is_some();
        let target = self.target(cx);
        let os = target.as_ref().and_then(|(a, p)| s.found_for(a, *p)).map(|f| f.os);
        let settings = s.cfg.settings.for_host(os);
        let hevc_ok = s.hevc;
        let native = s.native_size(target.as_ref());
        let remember = s.remember;

        let size = settings.resolution.estimate(native);
        let hevc = settings.use_hevc(size, hevc_ok.unwrap_or(true));
        let chroma_444 = hevc && settings.chroma_444;
        let kbps = settings.bitrate_kbps(size);
        let mut hints: Vec<&'static str> = Vec::new();
        if hevc && hevc_ok == Some(false) {
            hints.push("这台电脑不能解码 HEVC（显卡不支持 HEVC 硬件解码）：请改用 H.264。");
        }
        if settings.chroma_444 && settings.codec == CodecPref::H264 {
            hints.push("提示：4:4:4 清晰文字仅支持 H.265 (HEVC)，当前选择了 H.264，连接时会自动回退 4:2:0。");
        } else if settings.chroma_444 && hevc_ok == Some(false) {
            hints.push("这台电脑不支持 HEVC 硬件解码，4:4:4 清晰文字无法生效，连接时会自动回退 4:2:0。");
        }
        if kbps > 150_000 {
            hints.push("码率很高：需要千兆有线网络。Wi-Fi 下建议「超清」或更低。");
        }

        let fps_ix = FPS_CHOICES.iter().position(|f| *f == settings.fps);
        let fps_group = segmented(
            "fps",
            FPS_CHOICES.iter().map(|f| f.to_string()).collect(),
            fps_ix,
            busy,
            &theme,
            cx.listener(|this, ix: &usize, _, cx| {
                if let Some(f) = FPS_CHOICES.get(*ix) {
                    let f = *f;
                    this.state.update(cx, |s, cx| {
                        s.cfg.settings.fps = f;
                        s.save();
                        cx.notify();
                    });
                }
            }),
        );
        let q_ix = Quality::ALL.iter().position(|q| *q == settings.quality);
        let quality_group = segmented(
            "quality",
            Quality::ALL.iter().map(|q| q.label().to_string()).collect(),
            q_ix,
            busy,
            &theme,
            cx.listener(|this, ix: &usize, _, cx| {
                if let Some(q) = Quality::ALL.get(*ix) {
                    let q = *q;
                    this.state.update(cx, |s, cx| {
                        s.cfg.settings.quality = q;
                        s.save();
                        cx.notify();
                    });
                }
            }),
        );

        let action: AnyElement = match &s.running {
            None => Button::new("connect")
                .primary()
                .w(px(112.))
                .label("连接")
                .on_click(cx.listener(|this, _, _, cx| this.connect(cx)))
                .into_any_element(),
            Some(r) => Button::new("disconnect")
                .danger()
                .w(px(112.))
                .label(if r.connected() { "断开" } else { "取消" })
                .on_click(cx.listener(|this, _, _, cx| this.state.update(cx, |s, _| s.stop_session())))
                .into_any_element(),
        };
        let summary: AnyElement = match &s.running {
            Some(r) if r.connected() => status_item(theme.success, "会话进行中".into()).into_any_element(),
            Some(r) => status_item(theme.ring, format!("正在连接 {}…", target_string(&r.addr, r.port))).into_any_element(),
            None => div()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(format!(
                    "预计 {}×{} @ {} fps  ·  {}  ·  约 {:.0} Mbit/s",
                    size.0,
                    size.1,
                    settings.fps,
                    match (settings.codec == CodecPref::Riv, hevc, chroma_444) {
                        (true, _, _) => "RIV（无损混合）",
                        (false, true, true) => "HEVC 4:4:4",
                        (false, true, false) => "HEVC",
                        (false, false, _) => "H.264",
                    },
                    kbps as f64 / 1000.0
                ))
                .into_any_element(),
        };
        let status = s.running.as_ref().and_then(|r| {
            let st = r.ctl.status.lock().unwrap().clone();
            if !st.is_empty() {
                Some(st)
            } else if r.connected() {
                Some("远程窗口已打开。Ctrl+Alt+Shift+Q 断开，Ctrl+Alt+Shift+O 打开菜单。".to_string())
            } else {
                None
            }
        });
        let message = s.message.as_ref().map(|m| (m.error, m.text.clone()));
        let waking = s.waking.clone();
        let wake_retry = s.last_failed_target.as_ref().and_then(|(fa, fp)| {
            (s.running.is_none() && waking.is_none() && uulan_core::target::Target::is_lan(fa))
                .then(|| s.cfg.host(fa, *fp))
                .flatten()
                .filter(|h| h.mac.as_deref().and_then(uulan_core::wol::parse_mac).is_some())
                .map(|h| (h.addr.clone(), h.port))
        });
        let show_display = !self.display_ids.is_empty();
        let field_w = px(330.);

        group(&theme)
            .child(
                v_flex()
                    .gap_3()
                    .p_4()
                    .child(form_row("地址", Input::new(&self.addr).disabled(busy).w(field_w), &theme))
                    .child(form_row(
                        "密码",
                        h_flex()
                            .gap_4()
                            .child(Input::new(&self.password).mask_toggle().disabled(busy).w(px(210.)))
                            .child(
                                Checkbox::new("remember")
                                    .label("记住密码")
                                    .checked(remember)
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, c: &bool, _, cx| {
                                        let c = *c;
                                        this.state.update(cx, |s, cx| {
                                            s.remember = c;
                                            cx.notify();
                                        });
                                    })),
                            ),
                        &theme,
                    ))
                    .when(show_display, |d| d.child(form_row("显示器", Select::new(&self.display).disabled(busy).w(field_w), &theme)))
                    .child(form_row("分辨率", Select::new(&self.resolution).disabled(busy).w(field_w), &theme))
                    .child(form_row("帧率", fps_group, &theme))
                    .child(form_row("画质", quality_group, &theme))
                    .when(settings.quality == Quality::Custom, |d| {
                        d.child(form_row(
                            "码率",
                            h_flex()
                                .gap_2()
                                .child(Input::new(&self.custom_mbps).disabled(busy).w(px(90.)))
                                .child(div().text_sm().text_color(theme.muted_foreground).child("Mbit/s（2–400）")),
                            &theme,
                        ))
                    })
                    .child(form_row("编码", Select::new(&self.codec).disabled(busy).w(field_w), &theme))
                    .children(hints.into_iter().map(|h| div().text_sm().text_color(theme.warning).child(h))),
            )
            .child(
                h_flex()
                    .px_4()
                    .py_3()
                    .gap_4()
                    .justify_between()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w(px(0.))
                            .gap_1()
                            .child(summary)
                            .children(status.map(|t| div().text_sm().text_color(theme.muted_foreground).child(t)))
                            .when_some(waking.clone(), |d, w| {
                                d.child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(status_item(
                                            theme.ring,
                                            format!("正在唤醒「{}」并等待上线… {}s / 45s", w.name, w.elapsed_secs),
                                        ))
                                        .child(
                                            Button::new("cancel-wake")
                                                .ghost()
                                                .xsmall()
                                                .label("取消唤醒")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.state.update(cx, |s, cx| {
                                                        s.cancel_wake();
                                                        cx.notify();
                                                    });
                                                })),
                                        ),
                                )
                            })
                            .children(message.map(|(err, t)| {
                                div().text_sm().text_color(if err { theme.danger } else { theme.muted_foreground }).child(t)
                            }))
                            .when_some(wake_retry, |d, (wa, wp)| {
                                d.child(
                                    h_flex().pt_1().child(
                                        Button::new("wake-reconnect")
                                            .small()
                                            .label("发送 WOL 唤醒并等待连接")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let pw = this.password.read(cx).value().to_string();
                                                let target_s = target_string(&wa, wp);
                                                this.state.update(cx, |s, cx| {
                                                    let req = s.build_connect_request(&target_s, &pw).ok();
                                                    s.wake_host(&wa, wp, req, cx);
                                                });
                                            })),
                                    ),
                                )
                            }),
                    )
                    .child(div().flex_none().child(action)),
            )
    }

    /// 选择图片…: the picture sent to the host when this viewer turns on the privacy screen.
    fn pick_privacy_image(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("用作隐私屏".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else { return };
            let Some(p) = paths.into_iter().next() else { return };
            // Shrinking a large picture takes a moment: off the UI thread.
            let r = cx.background_executor().spawn(async move { crate::picture::set_privacy_image_file(&p) }).await;
            let _ = this.update(cx, |this, cx| {
                match r {
                    Ok(()) => {
                        this.privacy_img_error = None;
                        let s = this.state.read(cx);
                        s.notify_privacy_image_changed();
                        this.privacy_img_note =
                            s.running.is_some().then(|| "图片已保存；正在进行的会话里会马上换上。".into());
                    }
                    Err(e) => {
                        this.privacy_img_error = Some(e);
                        this.privacy_img_note = None;
                    }
                }
                this.privacy_img = None;
                cx.notify();
            });
        })
        .detach();
    }

    fn clear_privacy_image(&mut self, cx: &mut Context<Self>) {
        match uulan_core::config::set_privacy_image(None) {
            Ok(()) => {
                self.privacy_img_error = None;
                let s = self.state.read(cx);
                s.notify_privacy_image_changed();
                self.privacy_img_note =
                    s.running.is_some().then(|| "已恢复默认黑屏；正在进行的会话里会马上换上。".into());
            }
            Err(e) => {
                self.privacy_img_error = Some(e);
                self.privacy_img_note = None;
            }
        }
        self.privacy_img = None;
        cx.notify();
    }

    /// 隐私屏图片 on the 设置 page: what this viewer sends to the host when turning on the privacy screen.
    fn privacy_image_row(&mut self, first: bool, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let pic = self.privacy_img.get_or_insert_with(privacy_preview).clone();
        let preview = div()
            .w(px(128.))
            .h(px(72.))
            .rounded(px(4.))
            .overflow_hidden()
            .border_1()
            .border_color(theme.border)
            .bg(black())
            .flex()
            .items_center()
            .justify_center()
            .map(|d| match pic.clone() {
                Some(img) => d.child(img_el(img).size_full().object_fit(ObjectFit::Cover)),
                None => d.child(div().text_size(px(11.)).text_color(white().opacity(0.6)).child("黑屏")),
            });
        let buttons = h_flex()
            .gap_1()
            .child(
                Button::new("privacy-pick")
                    .outline()
                    .small()
                    .label(if pic.is_some() { "更换图片…" } else { "选择图片…" })
                    .on_click(cx.listener(|this, _, _, cx| this.pick_privacy_image(cx))),
            )
            .when(pic.is_some(), |d| {
                d.child(
                    Button::new("privacy-clear")
                        .ghost()
                        .small()
                        .label("恢复黑屏")
                        .on_click(cx.listener(|this, _, _, cx| this.clear_privacy_image(cx))),
                )
            });
        setting_row(
            "隐私屏图片",
            Some(
                match (&self.privacy_img_error, &self.privacy_img_note) {
                    (Some(e), _) => e.clone(),
                    (None, Some(n)) => n.clone(),
                    (None, None) => {
                        "开启隐私屏时在对方电脑屏幕上显示的画面；不设置就是黑屏。会话中也可以在菜单「隐私屏图片」里随时更换。".into()
                    }
                }
                .into(),
            ),
            h_flex().gap_3().child(preview).child(buttons),
            first,
            theme,
        )
        .into_any_element()
    }

    fn pick_save_dir(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("放在这里".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else { return };
            let Some(dir) = paths.into_iter().next() else { return };
            // May wait for a sleeping drive or for the person (macOS asks about some folders).
            let (d, r) = cx
                .background_executor()
                .spawn(async move {
                    let r = uulan_core::files::check_save_dir(&dir);
                    (dir, r)
                })
                .await;
            let _ = this.update(cx, |this, cx| match (r, d.to_str()) {
                (Ok(()), Some(path)) => this.set_save_dir(path.to_string(), cx),
                (Ok(()), None) => {
                    this.save_dir_error = Some("这个文件夹的名字里有不能识别的字符，请换一个".into());
                    cx.notify();
                }
                (Err(e), _) => {
                    this.save_dir_error = Some(format!("不能往 {} 里放文件：{e}", d.display()));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Empty: Downloads.
    fn set_save_dir(&mut self, dir: String, cx: &mut Context<Self>) {
        self.save_dir_error = None;
        self.state.update(cx, |s, cx| {
            s.cfg.save_dir = dir;
            s.save();
            cx.notify();
        });
        cx.notify();
    }

    fn save_dir_row(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let dir = self.state.read(cx).cfg.save_dir.clone();
        let chosen = !dir.is_empty();
        let desc = match &self.save_dir_error {
            Some(e) => e.clone(),
            None if chosen => format!("{dir}（这个文件夹用不了时，比如移动硬盘没插，改放「下载」）"),
            None => "「下载」文件夹".into(),
        };
        let buttons = h_flex()
            .gap_1()
            .child(
                Button::new("save-dir-pick")
                    .outline()
                    .small()
                    .label("更改…")
                    .on_click(cx.listener(|this, _, _, cx| this.pick_save_dir(cx))),
            )
            .when(chosen, |d| {
                d.child(
                    Button::new("save-dir-clear")
                        .ghost()
                        .small()
                        .label("恢复默认")
                        .on_click(cx.listener(|this, _, _, cx| this.set_save_dir(String::new(), cx))),
                )
            });
        setting_row("保存位置", Some(desc.into()), buttons, true, theme).into_any_element()
    }

    /// 隐私屏 on the 本机 page: the key that takes it away at this computer.
    fn privacy_block(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let hotkey = "Ctrl+Alt+P";
        v_flex()
            .gap_2()
            .child(section_with_hint("隐私屏", "对方在控制时可以让这台电脑的屏幕变黑或显示图片", &theme))
            .child(group(&theme).child(setting_row(
                "在这台电脑上关掉",
                Some(
                    format!(
                        "隐私屏或熄屏开着时，在这台电脑的键盘上按 {hotkey} 就能关掉，屏幕马上恢复，对方会收到提示。"
                    )
                    .into(),
                ),
                div().font_family(theme.mono_font_family.clone()).text_sm().child(hotkey),
                true,
                &theme,
            )))
            .into_any_element()
    }

    fn p2p_host_controls(&self, cx: &mut Context<Self>) -> AnyElement {
        use uulan_core::target::{ConnPath, P2pState, Target};
        let s = self.state.read(cx);
        let enabled = s.cfg.host.p2p_enabled;
        let status = s.p2p_status();
        let state = match status.state {
            P2pState::Connecting => "连接中",
            P2pState::Offline => "离线",
            P2pState::Online => "在线",
        };
        let mut block = v_flex().gap_2().child(setting_row(
            "允许 P2P 跨网络连接", Some(state.into()),
            Switch::new("p2p-enabled").checked(enabled).on_click(cx.listener(|this, on: &bool, _, cx| {
                this.state.update(cx, |s, cx| s.update_p2p(|cfg| cfg.p2p_enabled = *on, false, cx));
            })), true, cx.theme(),
        ));
        if !enabled { return block.into_any_element(); }
        if let Some(relay) = status.relay_url { block = block.child(format!("中继：{relay}")); }
        if let Some(peer) = status.remote_id {
            let path = match status.path {
                Some(ConnPath::Direct(_)) => "P2P 直连",
                Some(ConnPath::Relay(_)) => "中继 Relay",
                None => "P2P",
            };
            block = block.child(format!("{path} · {}", peer.chars().take(12).collect::<String>()));
        }
        if let Some(id) = status.endpoint_id {
            let invitation = Target::invitation(&id, self.qr_password.then_some(s.cfg.host.password.as_str()));
            block = block.child(format!("设备 ID：{id}")).child(
                h_flex().gap_2()
                    .child(Button::new("p2p-id-copy").label("复制设备 ID").on_click(move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(id.clone()));
                    }))
                    .child(Button::new("p2p-reset").label(if self.confirm_p2p_reset { "确认更换设备 ID" } else { "重置密钥" })
                        .on_click(cx.listener(|this, _, _, cx| {
                            if this.confirm_p2p_reset {
                                this.state.update(cx, |s, cx| s.update_p2p(|_| {}, true, cx));
                            }
                            this.confirm_p2p_reset = !this.confirm_p2p_reset;
                            cx.notify();
                        })))
                    .child(Checkbox::new("p2p-qr-pw").label("二维码包含密码").checked(self.qr_password)
                        .on_click(cx.listener(|this, on: &bool, _, cx| { this.qr_password = *on; cx.notify(); })))
            );
            if let Ok(code) = qrcode::QrCode::new(invitation.as_bytes()) {
                let width = code.width();
                let side = px(((width + 8) * 3) as f32);
                block = block.child(canvas(|_, _, _| (), move |bounds, _, window, _| {
                    window.paint_quad(fill(bounds, rgb(0xffffff)));
                    for y in 0..width {
                        for x in 0..width {
                            if code[(x, y)] == qrcode::Color::Dark {
                                let origin = bounds.origin + point(px(((x+4)*3) as f32), px(((y+4)*3) as f32));
                                window.paint_quad(fill(Bounds::new(origin, size(px(3.), px(3.))), rgb(0)));
                            }
                        }
                    }
                }).size(side));
            }
        }
        block.into_any_element()
    }

    fn host_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let s = self.state.read(cx);
        let theme = cx.theme().clone();
        if !s.host_supported() {
            return v_flex()
                .gap_3()
                .child(page_header("本机", "让其他设备控制这台电脑", None, &theme))
                .child(
                    div()
                        .text_color(theme.muted_foreground)
                        .child("这个系统上的 uulan 还不能被控。"),
                )
                .into_any_element();
        }
        let on = s.host_on;
        let show_hud = s.cfg.host.show_hud;
        let pw = s.cfg.host.password.clone();
        let port = s.cfg.host.port;
        let addrs = s.local_addresses();
        let peer = s.host_peer.clone();
        let error = s.host_error.clone();
        let name = s.platform.device_name.clone();
        let perms = s.platform.host.as_ref().map(|h| h.permissions()).unwrap_or_default();
        let shown_pw = if self.show_host_password || pw.is_empty() { pw.clone() } else { "••••••".into() };

        let status: AnyElement = match (&peer, on) {
            (Some(p), _) => h_flex()
                .gap_3()
                .child(status_item(theme.success, format!("正在被控制：{p}")))
                .child(
                    Button::new("host-disconnect")
                        .danger()
                        .xsmall()
                        .label("断开")
                        .on_click(cx.listener(|this, _, _, cx| this.state.update(cx, |s, _| s.host_disconnect()))),
                )
                .into_any_element(),
            (None, true) => status_item(theme.success, "正在等待连接".into()).into_any_element(),
            (None, false) => {
                status_item(theme.muted_foreground.opacity(0.6), "未开启：其他设备无法控制这台电脑".into()).into_any_element()
            }
        };
        let addr_rows = if addrs.is_empty() {
            vec![div().child("（没有可用的网络）").into_any_element()]
        } else {
            addrs
                .into_iter()
                .map(|(a, kind)| {
                    let text = if port == uulan_core::proto::DEFAULT_PORT { a } else { format!("{a}:{port}") };
                    h_flex()
                        .gap_2()
                        .child(div().font_family(theme.mono_font_family.clone()).text_sm().child(text))
                        .when(!kind.is_empty(), |d| d.child(tag(kind, &theme)))
                        .into_any_element()
                })
                .collect()
        };
        let pw_edit = v_flex()
            .gap_1()
            .child(
                h_flex()
                    .gap_2()
                    .child(Input::new(&self.host_pw).w(px(210.)))
                    .child(
                        Button::new("pw-save")
                            .primary()
                            .small()
                            .label("保存")
                            .on_click(cx.listener(|this, _, _, cx| this.save_host_password(cx))),
                    )
                    .child(Button::new("pw-cancel").ghost().small().label("取消").on_click(cx.listener(|this, _, _, cx| {
                        this.editing_host_pw = false;
                        this.host_pw_error = None;
                        cx.notify();
                    }))),
            )
            .child(match self.host_pw_error {
                Some(why) => div().text_sm().text_color(theme.danger).child(why),
                None => div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("对方连接时输入这个密码。保存后，正在进行的连接不受影响。"),
            });
        let pw_row = h_flex()
            .gap_1()
            .child(div().font_family(theme.mono_font_family.clone()).text_lg().min_w(px(90.)).child(shown_pw))
            .child(
                Button::new("pw-show")
                    .icon(if self.show_host_password { IconName::EyeOff } else { IconName::Eye })
                    .ghost()
                    .small()
                    .tooltip(if self.show_host_password { "隐藏" } else { "显示" })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_host_password = !this.show_host_password;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("pw-copy")
                    .icon(IconName::Copy)
                    .ghost()
                    .small()
                    .tooltip("复制地址和密码")
                    .on_click(cx.listener(|this, _, _, cx| {
                        let text = this.state.read(cx).host_info_text();
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                    })),
            )
            .child(
                Button::new("pw-new")
                    .icon(IconName::RefreshCw)
                    .label("更换密码")
                    .ghost()
                    .small()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_host_password = true;
                        this.state.update(cx, |s, cx| s.host_new_password(cx));
                    })),
            )
            .child(
                Button::new("pw-custom")
                    .label("自定义")
                    .ghost()
                    .small()
                    .on_click(cx.listener(|this, _, window, cx| this.edit_host_password(window, cx))),
            );
        let pw_row = if self.editing_host_pw { pw_edit.into_any_element() } else { pw_row.into_any_element() };
        // 允许被控 is on but the system hasn't given uulan what hosting needs (macOS: Screen
        // Recording, Accessibility): the permissions come first on the page, as the thing to do.
        let needs_perm = on && perms.iter().any(|p| p.required && !p.granted);
        // Or one whose absence breaks everyday use (Windows: no system service and not run as
        // administrator): also first, in warning colours, so it can't be missed.
        let warning = (on && !needs_perm).then(|| perms.iter().filter(|p| !p.granted).find_map(|p| p.warning)).flatten();
        let perm_block = (!perms.is_empty()).then(|| {
            let mut g = group(&theme);
            if let Some(w) = warning {
                g = g.border_color(theme.warning).child(warning_banner(w.short, w.detail, &theme));
            }
            if needs_perm {
                g = g.border_color(theme.warning).child(
                    v_flex()
                        .px_4()
                        .py_3()
                        .gap_1()
                        .child(status_item(theme.warning, "还差系统权限：其他设备现在还控制不了这台电脑".into()))
                        .child(div().text_sm().text_color(theme.muted_foreground).child("点下面的按钮允许。")),
                );
            }
            for (i, p) in perms.iter().enumerate() {
                let state: AnyElement = if p.granted {
                    div().text_sm().text_color(theme.success).child(format!("✓ {}", p.done)).into_any_element()
                } else {
                    Button::new(("perm-open", i))
                        .when(warning.is_some() && p.warning.is_some(), |b| b.primary())
                        .when(warning.is_none() || p.warning.is_none(), |b| b.outline())
                        .small()
                        .label(p.action)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(h) = this.state.read(cx).platform.host.clone() {
                                h.open_permission_settings(i);
                            }
                        }))
                        .into_any_element()
                };
                let desc = (!p.granted).then(|| SharedString::from(p.hint));
                g = g.child(setting_row(p.name, desc, state, i == 0 && !needs_perm && warning.is_none(), &theme));
            }
            v_flex()
                .gap_2()
                .child(section("系统权限", &theme))
                .child(g)
                .when(cfg!(windows), |c| {
                    c.child(div().text_sm().text_color(theme.muted_foreground).child(
                        "系统服务以 SYSTEM 身份在这台电脑上运行被控端，安装时 Windows 会请求管理员授权；装好后 uulan 会自动重启一次。",
                    ))
                })
                .into_any_element()
        });
        let (perm_top, perm_bottom) =
            if needs_perm || warning.is_some() { (perm_block, None) } else { (None, perm_block) };
        let privacy = self.privacy_block(cx);
        v_flex()
            .gap_5()
            .child(page_header("本机", "让其他设备控制这台电脑", None, &theme))
            .children(perm_top)
            .child(self.p2p_host_controls(cx))
            .child(
                group(&theme)
                    .child(setting_row(
                        "允许其他设备控制这台电脑",
                        Some("对方在 uulan 的设备列表里会看到这台电脑，输入下面的密码即可连接。".into()),
                        Switch::new("host-enabled").checked(on).on_click(cx.listener(|this, c: &bool, _, cx| {
                            let c = *c;
                            this.state.update(cx, |s, cx| s.set_host_enabled(c, cx));
                        })),
                        true,
                        &theme,
                    ))
                    .when(cfg!(windows), |g| {
                        g.child(setting_row(
                            "被控时显示顶部状态条",
                            Some("被控期间在桌面顶部显示半透明状态条，可一键冻结远程输入（Ctrl+Alt+L）或断开连接；对方画面中不可见。".into()),
                            Switch::new("host-hud").checked(show_hud).on_click(cx.listener(|this, c: &bool, _, cx| {
                                let c = *c;
                                this.state.update(cx, |s, cx| {
                                    s.cfg.host.show_hud = c;
                                    s.save();
                                    cx.notify();
                                });
                            })),
                            false,
                            &theme,
                        ))
                    })
                    .child(
                        v_flex()
                            .px_4()
                            .py_3()
                            .gap_1()
                            .border_t_1()
                            .border_color(theme.border)
                            .text_sm()
                            .child(status)
                            .children(error.map(|e| div().text_color(theme.danger).child(e))),
                    ),
            )
            .child(
                v_flex().gap_2().child(section("连接信息", &theme)).child(
                    group(&theme)
                        .child(info_row("设备名", div().child(name), true, &theme))
                        .child(info_row("地址", v_flex().gap_1().children(addr_rows), false, &theme))
                        .child(info_row(
                            "端口",
                            div().text_sm().child(format!("TCP {port} / UDP {}（发现 {}）", port + 1, port + 2)),
                            false,
                            &theme,
                        ))
                        .child(info_row("密码", pw_row, false, &theme)),
                ),
            )
            .child(privacy)
            .children(perm_bottom)
            .child(div().text_sm().text_color(theme.muted_foreground).child(
                "第一次开启时 Windows 防火墙可能会询问是否允许 uulan 访问网络，请勾选「专用网络」并允许。",
            ))
            .into_any_element()
    }

    fn settings_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let s = self.state.read(cx);
        let theme = cx.theme().clone();
        let st = s.cfg.settings.clone();
        let ui = s.cfg.ui.clone();
        let busy = s.running.is_some();
        let (autostart_on, autostart_busy, autostart_error) = (s.autostart, s.autostart_busy, s.autostart_error.clone());
        type Set = fn(&mut uulan_core::config::Config, bool);
        let toggle = |id: &'static str, label: &'static str, tip: &'static str, value: bool, set: Set, first: bool, cx: &mut Context<Self>| {
            setting_row(
                label,
                Some(tip.into()),
                Switch::new(id).checked(value).small().disabled(busy).on_click(cx.listener(move |this, c: &bool, _, cx| {
                    let c = *c;
                    this.state.update(cx, |s, cx| {
                        set(&mut s.cfg, c);
                        s.save();
                        cx.notify();
                    });
                })),
                first,
                &theme,
            )
        };
        let appearance_ix = Appearance::ALL.iter().position(|a| *a == ui.appearance);
        let appearance = segmented(
            "appearance-choice",
            Appearance::ALL.iter().map(|a| a.label().to_string()).collect(),
            appearance_ix,
            false,
            &theme,
            cx.listener(|this, ix: &usize, _, cx| {
                if let Some(a) = Appearance::ALL.get(*ix) {
                    this.set_appearance(*a, cx);
                }
            }),
        );
        let chroma_no_hevc = s.hevc == Some(false);
        let chroma_h264 = st.codec == CodecPref::H264;
        let chroma_disabled = busy || chroma_no_hevc || chroma_h264;
        let chroma_tip = if chroma_no_hevc {
            "这台电脑不支持 HEVC 硬件解码，无法开启 4:4:4"
        } else if chroma_h264 {
            "当前在「设备」页选择了 H.264，仅 H.265 (HEVC) 支持 4:4:4"
        } else {
            "开启后局域网小字与代码边缘更锐利，需双方硬件支持；不支持时自动回退 4:2:0"
        };
        let fullscreen_tip = "连接后直接无边框全屏（Ctrl+Alt+Shift+F 切换）";
        let toolbar_tip = "全屏时屏幕顶部的小按钮，点一下打开菜单（Ctrl+Alt+Shift+T）";
        let privacy_img = self.privacy_image_row(false, &theme, cx);
        let save_dir = self.save_dir_row(&theme, cx);
        let autostart = autostart_on.map(|on| {
            let tip = match &autostart_error {
                Some(e) => e.clone(),
                None => "登录 Windows 后在托盘里启动 uulan，不打开主窗口；改动时 Windows 可能请求管理员授权".to_string(),
            };
            setting_row(
                "开机启动",
                Some(tip.into()),
                Switch::new("autostart").checked(on).small().disabled(autostart_busy).on_click(cx.listener(
                    |this, c: &bool, _, cx| {
                        let c = *c;
                        this.state.update(cx, |s, cx| s.set_autostart(c, cx));
                    },
                )),
                false,
                &theme,
            )
        });
        v_flex()
            .gap_5()
            .child(page_header("设置", "保存在本机，下次启动沿用", None, &theme))
            .child(self.p2p_settings_panel(cx))
            .child(self.easytier_settings_panel(cx))
            .child(
                v_flex().gap_2().child(section("外观", &theme)).child(group(&theme).child(setting_row(
                    "主题",
                    Some("浅色或深色；跟随系统时随系统设置自动切换".into()),
                    appearance,
                    true,
                    &theme,
                ))),
            )
            .child(
                v_flex().gap_2().child(section_with_hint("远程会话", "下次连接生效，会话中可在工具条里改", &theme)).child(
                    group(&theme)
                        .child(toggle("audio", "声音", "播放对方电脑的声音（48 kHz 立体声）", st.audio, |c, v| c.settings.audio = v, true, cx))
                        .child(toggle("clipboard", "剪贴板同步", "两边复制的文本与文件自动同步", st.clipboard, |c, v| c.settings.clipboard = v, false, cx))
                        .child(setting_row(
                            "4:4:4 清晰文字（办公/代码）",
                            Some(chroma_tip.into()),
                            Switch::new("chroma_444")
                                .checked(st.chroma_444 && !chroma_no_hevc && !chroma_h264)
                                .small()
                                .disabled(chroma_disabled)
                                .on_click(cx.listener(|this, c: &bool, _, cx| {
                                    let c = *c;
                                    this.state.update(cx, |s, cx| {
                                        s.cfg.settings.chroma_444 = c;
                                        s.save();
                                        cx.notify();
                                    });
                                })),
                            false,
                            &theme,
                        ))
                        .child(toggle("fullscreen", "全屏启动", fullscreen_tip, st.fullscreen, |c, v| c.settings.fullscreen = v, false, cx))
                        .when(cfg!(windows), |g| {
                            g.child(toggle(
                                "vsync",
                                "垂直同步",
                                "画面无撕裂，但多 0–1 帧延迟；默认关闭以获得最低延迟",
                                st.vsync,
                                |c, v| c.settings.vsync = v,
                                false,
                                cx,
                            ))
                        })
                        .child(toggle(
                            "cursor",
                            "光标画进视频",
                            "默认用本地光标，鼠标手感不受视频延迟影响；打开后显示对方画面里的光标",
                            st.cursor_in_video,
                            |c, v| c.settings.cursor_in_video = v,
                            false,
                            cx,
                        ))
                        .child(toggle(
                            "stats",
                            "显示统计",
                            "在标题栏和工具条显示帧率、延迟、码率",
                            st.show_stats,
                            |c, v| c.settings.show_stats = v,
                            false,
                            cx,
                        ))
                        .child(toggle("toolbar", "全屏时显示悬浮按钮", toolbar_tip, st.show_toolbar, |c, v| c.settings.show_toolbar = v, false, cx))
                        .child(privacy_img),
                ),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(section_with_hint("快捷键", "点击按键即可修改，支持自定义修饰键组合", &theme))
                    .child(self.hotkeys_group(busy, &theme, cx)),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(section_with_hint("收到的文件", "对方发来的和从对方下载的，控制和被控时都放在这里", &theme))
                    .child(group(&theme).child(save_dir)),
            )
            .child(
                v_flex().gap_2().child(section("程序", &theme)).child(
                    group(&theme)
                        .child(toggle(
                            "tray",
                            "关闭窗口时留在托盘",
                            "关掉主窗口后仍可被控、可从托盘图标打开",
                            ui.close_to_tray,
                            |c, v| c.ui.close_to_tray = v,
                            true,
                            cx,
                        ))
                        .child(toggle(
                            "hide",
                            "会话开始后最小化主窗口",
                            "断开后自动回来",
                            ui.hide_during_session,
                            |c, v| c.ui.hide_during_session = v,
                            false,
                            cx,
                        ))
                        .children(autostart),
                ),
            )
            .into_any_element()
    }

    fn apply_hotkey_slot(&mut self, slot: &'static str, sc: u16, cx: &mut Context<Self>) {
        let mut hk = self.state.read(cx).cfg.settings.hotkeys.clone();
        if let Some(dup) = hk.find_conflict(slot, sc) {
            self.hotkey_error = Some((slot, format!("该按键已被「{dup}」占用")));
            cx.notify();
            return;
        }
        hk.set_slot(slot, sc);
        self.capturing_hotkey = None;
        self.hotkey_error = None;
        self.state.update(cx, |s, cx| {
            s.cfg.settings.hotkeys = hk;
            s.save();
            cx.notify();
        });
    }

    fn hotkeys_group(&mut self, busy: bool, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let hk = self.state.read(cx).cfg.settings.hotkeys.clone();
        let mods_ix = HotkeyMods::ALL.iter().position(|m| *m == hk.mods);
        let mods_ctrl = segmented(
            "hotkey-mods",
            HotkeyMods::ALL.iter().map(|m| m.label().to_string()).collect(),
            mods_ix,
            busy,
            theme,
            cx.listener(|this, ix: &usize, _, cx| {
                if let Some(&m) = HotkeyMods::ALL.get(*ix) {
                    this.state.update(cx, |s, cx| {
                        s.cfg.settings.hotkeys.mods = m;
                        s.save();
                        cx.notify();
                    });
                }
            }),
        );
        let mut box_el = group(theme)
            .child(setting_row(
                "修饰键组合",
                Some("触发以下本地快捷键时需同时按下的修饰键".into()),
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(mods_ctrl)
                    .child(
                        Button::new("hotkey-reset")
                            .label("恢复默认")
                            .small()
                            .ghost()
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.capturing_hotkey = None;
                                this.hotkey_error = None;
                                this.state.update(cx, |s, cx| {
                                    s.cfg.settings.hotkeys = HotkeyConfig::default();
                                    s.save();
                                    cx.notify();
                                });
                            })),
                    ),
                true,
                theme,
            ));

        for (idx, (slot, label, sc)) in hk.slots().into_iter().enumerate() {
            let capturing = self.capturing_hotkey == Some(slot);
            let err_msg = self.hotkey_error.as_ref().filter(|(s, _)| *s == slot).map(|(_, m)| m.clone());
            let badge = if capturing {
                "请按键…".to_string()
            } else {
                hk.format_shortcut(true, sc).unwrap_or_else(|| "已禁用".into())
            };
            let btn = Button::new(("hotkey-slot", idx))
                .label(badge)
                .small()
                .when(!capturing, |b| b.outline())
                .when(capturing, |b| b.primary())
                .disabled(busy)
                .on_click(cx.listener(move |this, _, window, cx| {
                    if this.capturing_hotkey == Some(slot) {
                        this.capturing_hotkey = None;
                        this.hotkey_error = None;
                    } else {
                        this.capturing_hotkey = Some(slot);
                        this.hotkey_error = None;
                        window.focus(&this.hotkey_focus, cx);
                    }
                    cx.notify();
                }));

            let picker = capturing.then(|| {
                let quick_keys = HotkeyConfig::letter_scancodes().iter().copied();
                h_flex()
                    .px_4()
                    .pb_3()
                    .gap_1()
                    .flex_wrap()
                    .children(quick_keys.map(|(ksc, kname)| {
                        Button::new(("hk-pick", ksc as usize))
                            .label(kname)
                            .xsmall()
                            .ghost()
                            .on_click(cx.listener(move |this, _, _, cx| this.apply_hotkey_slot(slot, ksc, cx)))
                    }))
                    .child(
                        Button::new(("hk-disable", idx))
                            .label("禁用")
                            .xsmall()
                            .ghost()
                            .on_click(cx.listener(move |this, _, _, cx| this.apply_hotkey_slot(slot, 0, cx))),
                    )
                    .child(
                        Button::new(("hk-cancel", idx))
                            .label("取消")
                            .xsmall()
                            .ghost()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.capturing_hotkey = None;
                                this.hotkey_error = None;
                                cx.notify();
                            })),
                    )
            });

            box_el = box_el
                .child(setting_row(
                    label,
                    err_msg.map(SharedString::from),
                    btn,
                    false,
                    theme,
                ))
                .children(picker);
        }
        box_el
    }

    fn about_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let dir = uulan_core::config::data_dir().map(|d| d.display().to_string()).unwrap_or_default();
        let hk = self.state.read(cx).cfg.settings.hotkeys.clone();
        let mut shortcuts = group(&theme);
        for (i, (_, label, sc)) in hk.slots().into_iter().enumerate() {
            let combo = if sc == 0 {
                div().text_sm().text_color(theme.muted_foreground).child("已禁用").into_any_element()
            } else {
                let klabel = HotkeyConfig::scancode_label(sc);
                let mut caps: Vec<String> = hk.mods.caps().iter().map(|s| (*s).to_string()).collect();
                caps.push(klabel);
                h_flex().gap_1().children(caps.into_iter().map(|c| kbd(c, &theme))).into_any_element()
            };
            shortcuts = shortcuts.child(
                h_flex()
                    .px_4()
                    .py_2()
                    .justify_between()
                    .when(i > 0, |d| d.border_t_1().border_color(theme.border))
                    .child(div().text_sm().child(label))
                    .child(combo),
            );
        }
        v_flex()
            .gap_5()
            .child(page_header(
                "关于",
                "局域网低延迟远程桌面",
                None,
                &theme,
            ))
            .child(
                group(&theme).child(
                    v_flex()
                        .px_4()
                        .py_3()
                        .gap_0p5()
                        .child(div().font_weight(FontWeight::SEMIBOLD).child(format!("uulan {}", app_version())))
                        .child(
                            div()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child(format!("协议 v{}  ·  Windows", uulan_core::proto::VERSION)),
                        ),
                ),
            )
            .child(v_flex().gap_2().child(section("远程窗口快捷键", &theme)).child(shortcuts))
            .child(
                v_flex().gap_2().child(section("配置和日志", &theme)).child(
                    group(&theme)
                        .child(
                            h_flex()
                                .px_4()
                                .py_2()
                                .gap_2()
                                .justify_between()
                                .child(div().text_sm().font_family(theme.mono_font_family.clone()).child(dir.clone()))
                                .child(
                                    Button::new("copy-dir")
                                        .icon(IconName::Copy)
                                        .ghost()
                                        .xsmall()
                                        .tooltip("复制路径")
                                        .on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(dir.clone()))),
                                ),
                        )
                        .child(self.doctor_row(cx))
                        .child(self.log_export_row(cx)),
                ),
            )
            .into_any_element()
    }

    fn p2p_settings_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let (fallback, probe_state, probe_supported) = {
            let s = self.state.read(cx);
            (
                s.cfg.host.p2p_relay_fallback,
                s.relay_probe.clone(),
                s.platform.probe_relays.is_some(),
            )
        };
        let probing = matches!(probe_state, RelayProbeState::Running);
        let probe_result = match probe_state {
            RelayProbeState::Done { ranked_custom, report } => Some((false, report, ranked_custom)),
            RelayProbeState::Failed(e) => Some((true, format!("测速失败：{e}"), Vec::new())),
            RelayProbeState::Idle | RelayProbeState::Running => None,
        };
        v_flex()
            .gap_2()
            .child(
                Button::new("p2p-settings")
                    .label(if self.p2p_settings_open { "收起 P2P 设置" } else { "展开 P2P 设置" })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.p2p_settings_open = !this.p2p_settings_open;
                        cx.notify();
                    })),
            )
            .when(self.p2p_settings_open, |d| {
                d.child(
                    group(&theme)
                        .child(setting_row(
                            "允许回退到默认 N0 中继",
                            Some("启用后，自定义中继不可用时自动尝试官方 N0 默认中继".into()),
                            Switch::new("p2p-relay-fallback")
                                .checked(fallback)
                                .small()
                                .on_click(cx.listener(|this, on: &bool, _, cx| {
                                    let on = *on;
                                    this.state.update(cx, |s, cx| {
                                        s.update_p2p(|cfg| cfg.p2p_relay_fallback = on, false, cx);
                                    });
                                })),
                            true,
                            &theme,
                        ))
                        .child(
                            v_flex()
                                .px_4()
                                .py_3()
                                .gap_2()
                                .border_t_1()
                                .border_color(theme.border)
                                .child(form_row("中继 URL", Input::new(&self.relay_urls), &theme))
                                .child(form_row("短 ID 服务", Input::new(&self.id_server), &theme))
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .child(
                                            Button::new("save-p2p")
                                                .label("保存 P2P 设置")
                                                .small()
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    let relays = this
                                                        .relay_urls
                                                        .read(cx)
                                                        .value()
                                                        .split(|c: char| c == ',' || c.is_whitespace())
                                                        .filter(|s| !s.is_empty())
                                                        .map(str::to_owned)
                                                        .collect();
                                                    let server = this.id_server.read(cx).value().trim().to_owned();
                                                    this.state.update(cx, |s, cx| {
                                                        s.update_p2p(
                                                            |cfg| {
                                                                cfg.p2p_relay_urls = relays;
                                                                cfg.p2p_id_server = server;
                                                            },
                                                            false,
                                                            cx,
                                                        )
                                                    });
                                                })),
                                        )
                                        .child(
                                            Button::new("probe-relays")
                                                .label(if probing { "测速中…" } else { "测速并排序" })
                                                .small()
                                                .loading(probing)
                                                .disabled(probing || !probe_supported)
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    let relays = this
                                                        .relay_urls
                                                        .read(cx)
                                                        .value()
                                                        .split(|c: char| c == ',' || c.is_whitespace())
                                                        .filter(|s| !s.is_empty())
                                                        .map(str::to_owned)
                                                        .collect();
                                                    this.state.update(cx, |s, cx| {
                                                        let inc = s.cfg.host.p2p_relay_fallback;
                                                        s.start_relay_probe(relays, inc);
                                                        cx.notify();
                                                    });
                                                })),
                                        ),
                                )
                                .when_some(probe_result, |box_el, (err, report, ranked_custom)| {
                                    let can_apply = !err && !ranked_custom.is_empty();
                                    let joined = ranked_custom.join(", ");
                                    box_el.child(
                                        v_flex()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .px_3()
                                                    .py_2()
                                                    .rounded(px(6.))
                                                    .bg(theme.secondary)
                                                    .border_1()
                                                    .border_color(theme.border)
                                                    .text_xs()
                                                    .font_family(theme.mono_font_family.clone())
                                                    .text_color(if err { theme.danger } else { theme.foreground })
                                                    .child(report),
                                            )
                                            .when(can_apply, |b| {
                                                b.child(
                                                    Button::new("apply-relay-order")
                                                        .label("应用优选顺序")
                                                        .small()
                                                        .on_click(cx.listener(move |this, _, window, cx| {
                                                            let list = ranked_custom.clone();
                                                            let text = joined.clone();
                                                            this.relay_urls.update(cx, |i, cx| i.set_value(text, window, cx));
                                                            this.state.update(cx, |s, cx| {
                                                                s.update_p2p(
                                                                    |cfg| cfg.p2p_relay_urls = list,
                                                                    false,
                                                                    cx,
                                                                )
                                                            });
                                                        })),
                                                )
                                            }),
                                    )
                                }),
                        ),
                )
            })
    }

    fn collect_easytier_cfg(&self, cx: &App) -> uulan_core::config::EasyTierConfig {
        let cur = &self.state.read(cx).cfg.easytier;
        let peers = self
            .et_peers
            .read(cx)
            .value()
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        uulan_core::config::EasyTierConfig {
            enabled: cur.enabled,
            binary_path: self.et_binary.read(cx).value().trim().to_owned(),
            network_name: self.et_network.read(cx).value().trim().to_owned(),
            network_secret: self.et_secret.read(cx).value().to_string(),
            peers,
            ipv4: self.et_ipv4.read(cx).value().trim().to_owned(),
            no_tun: cur.no_tun,
            port_forwards: cur.port_forwards.clone(),
        }
    }

    fn easytier_settings_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let (cfg, status, busy, err_msg, supported) = {
            let s = self.state.read(cx);
            (
                s.cfg.easytier.clone(),
                s.easytier_status.clone(),
                s.easytier_busy,
                s.easytier_error.clone(),
                s.platform.easytier.is_some(),
            )
        };
        let state_label = match status.state {
            crate::EasyTierState::NotInstalled => "未检测到 easytier-core.exe",
            crate::EasyTierState::Stopped => "已停止",
            crate::EasyTierState::Starting => "启动中…",
            crate::EasyTierState::Running => "运行中",
            crate::EasyTierState::Error => "启动异常",
        };
        let plugin_hint = uulan_core::config::easytier_plugin_dir()
            .map(|d| d.display().to_string())
            .unwrap_or_else(|| r"%APPDATA%\uulan\plugins\easytier".into());
        let install_note = match &status.binary_path {
            Some(p) => format!("已检测到：{p}"),
            None => format!("未内置二进制文件，可自行将 easytier-core.exe（及可选 easytier-cli.exe）放入 {plugin_hint} 或加入 PATH"),
        };
        v_flex()
            .gap_2()
            .child(
                Button::new("et-settings")
                    .label(if self.et_open {
                        "收起 严苛 NAT 破局（EasyTier 可选插件）"
                    } else {
                        "展开 严苛 NAT 破局（EasyTier 可选插件）"
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.et_open = !this.et_open;
                        cx.notify();
                    })),
            )
            .when(self.et_open, |d| {
                d.child(
                    group(&theme)
                        .child(setting_row(
                            "启用 EasyTier 组网插件",
                            Some(format!("状态：{state_label}。{install_note}").into()),
                            Switch::new("et-enabled")
                                .checked(cfg.enabled)
                                .small()
                                .disabled(busy || !supported)
                                .on_click(cx.listener(|this, on: &bool, _, cx| {
                                    let on = *on;
                                    let mut next = this.collect_easytier_cfg(cx);
                                    next.enabled = on;
                                    this.state.update(cx, |s, cx| {
                                        if !on || !next.network_name.is_empty() {
                                            s.apply_easytier(next);
                                        } else {
                                            s.cfg.easytier = next;
                                            s.cfg.save();
                                            s.easytier_error = Some("请先填写网络名称，再点击「保存并应用」".into());
                                        }
                                        cx.notify();
                                    });
                                })),
                            true,
                            &theme,
                        ))
                        .child(setting_row(
                            "无 TUN 模式（无需管理员权限）",
                            Some("不创建虚拟网卡，仅作为转发或配合端口转发规则使用".into()),
                            Switch::new("et-no-tun")
                                .checked(cfg.no_tun)
                                .small()
                                .on_click(cx.listener(|this, on: &bool, _, cx| {
                                    let on = *on;
                                    this.state.update(cx, |s, cx| {
                                        s.cfg.easytier.no_tun = on;
                                        s.cfg.save();
                                        cx.notify();
                                    });
                                })),
                            false,
                            &theme,
                        ))
                        .child(
                            v_flex()
                                .px_4()
                                .py_3()
                                .gap_2()
                                .border_t_1()
                                .border_color(theme.border)
                                .child(form_row("程序路径", Input::new(&self.et_binary), &theme))
                                .child(form_row("网络名称", Input::new(&self.et_network), &theme))
                                .child(form_row("网络密钥", Input::new(&self.et_secret), &theme))
                                .child(form_row("初始节点", Input::new(&self.et_peers), &theme))
                                .child(form_row("静态 IPv4", Input::new(&self.et_ipv4), &theme))
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .child(
                                            Button::new("et-apply")
                                                .label(if busy { "处理中…" } else { "保存并应用" })
                                                .small()
                                                .loading(busy)
                                                .disabled(busy || !supported)
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    let next = this.collect_easytier_cfg(cx);
                                                    this.state.update(cx, |s, cx| {
                                                        s.apply_easytier(next);
                                                        cx.notify();
                                                    });
                                                })),
                                        )
                                        .child(
                                            Button::new("et-refresh")
                                                .label("刷新状态")
                                                .small()
                                                .disabled(busy || !supported)
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.state.update(cx, |s, cx| {
                                                        s.refresh_easytier();
                                                        cx.notify();
                                                    });
                                                })),
                                        ),
                                )
                                .when_some(status.local_ipv4.clone(), |el, ip| {
                                    let ip_copy = ip.clone();
                                    el.child(
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .child(div().text_sm().child(format!("本机虚拟 IPv4：{ip}")))
                                            .child(
                                                Button::new("et-copy-ip")
                                                    .label("复制")
                                                    .small()
                                                    .on_click(move |_, _, cx| {
                                                        cx.write_to_clipboard(ClipboardItem::new_string(ip_copy.clone()));
                                                    }),
                                            ),
                                    )
                                })
                                .when_some(err_msg, |el, e| {
                                    el.child(div().text_xs().text_color(theme.danger).child(e))
                                })
                                .when_some(status.last_log.clone(), |el, line| {
                                    el.child(
                                        div()
                                            .text_xs()
                                            .font_family(theme.mono_font_family.clone())
                                            .text_color(theme.muted_foreground)
                                            .child(format!("日志：{line}")),
                                    )
                                })
                                .when(!status.peers.is_empty(), |el| {
                                    let mut list = v_flex().gap_1().child(
                                        div().text_xs().text_color(theme.muted_foreground).child("组网对端："),
                                    );
                                    for (idx, p) in status.peers.iter().enumerate() {
                                        let rtt = p.latency_ms.map_or("-".into(), |m| format!("{m} ms"));
                                        let label = format!("{}  ·  {}  ·  RTT {rtt}", p.hostname, p.ipv4);
                                        let target_ip = p.ipv4.clone();
                                        let has_ip = !target_ip.is_empty();
                                        list = list.child(
                                            h_flex()
                                                .gap_2()
                                                .justify_between()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_family(theme.mono_font_family.clone())
                                                        .child(label),
                                                )
                                                .when(has_ip, |row| {
                                                    row.child(
                                                        Button::new(("et-connect", idx))
                                                            .label("连此 IP")
                                                            .small()
                                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                                let ip = target_ip.clone();
                                                                this.addr.update(cx, |i, cx| i.set_value(ip, window, cx));
                                                                this.state.update(cx, |s, cx| {
                                                                    s.page = Page::Devices;
                                                                    cx.notify();
                                                                });
                                                            })),
                                                    )
                                                }),
                                        );
                                    }
                                    el.child(list)
                                }),
                        ),
                )
            })
    }

    /// 关于 → 配置和日志: read-only network diagnostics (UDP/NAT/Fake-IP/relay latencies).
    fn doctor_row(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let state = self.state.read(cx).doctor.clone();
        let running = matches!(state, crate::state::DoctorState::Running);
        let supported = self.state.read(cx).platform.run_doctor.is_some();
        let hint = "检测 IPv4/IPv6 UDP 打洞能力、NAT 类型、代理 Fake-IP 与中继延迟（约 3~7 秒）。结果也会附在「导出日志」中。";
        let result = match state {
            crate::state::DoctorState::Done(t) => Some((false, t)),
            crate::state::DoctorState::Failed(e) => Some((true, format!("诊断失败：{e}"))),
            crate::state::DoctorState::Idle | crate::state::DoctorState::Running => None,
        };
        v_flex()
            .px_4()
            .py_3()
            .gap_2()
            .border_t_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_6()
                    .justify_between()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w(px(0.))
                            .gap_0p5()
                            .child(div().child("网络诊断"))
                            .child(div().text_sm().text_color(theme.muted_foreground).child(hint)),
                    )
                    .child(
                        Button::new("net-doctor")
                            .icon(IconName::Globe)
                            .label(if running { "诊断中…" } else { "开始诊断" })
                            .small()
                            .loading(running)
                            .disabled(running || !supported)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| {
                                    s.start_doctor();
                                    cx.notify();
                                })
                            })),
                    ),
            )
            .when_some(result, |d, (err, text)| {
                d.child(
                    div()
                        .px_3()
                        .py_2()
                        .rounded(px(6.))
                        .bg(theme.secondary)
                        .border_1()
                        .border_color(theme.border)
                        .text_xs()
                        .font_family(theme.mono_font_family.clone())
                        .text_color(if err { theme.danger } else { theme.foreground })
                        .child(text),
                )
            })
    }

    /// 关于 → 配置和日志: everything for a bug report in one zip, shown in Explorer / Finder.
    fn log_export_row(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let export = self.state.read(cx).log_export.clone();
        let running = matches!(export, LogExport::Running);
        let hint = "把日志和这台电脑的系统、显卡、编码器信息打包成一个 zip，放到桌面。遇到问题时把它发给开发者，里面没有密码。";
        let result = match export {
            LogExport::Done(p) => Some((false, format!("已保存：{}", p.display()), Some(p))),
            LogExport::Failed(e) => Some((true, format!("导出失败：{e}"), None)),
            LogExport::Idle | LogExport::Running => None,
        };
        v_flex()
            .px_4()
            .py_3()
            .gap_2()
            .border_t_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_6()
                    .justify_between()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w(px(0.))
                            .gap_0p5()
                            .child(div().child("导出日志"))
                            .child(div().text_sm().text_color(theme.muted_foreground).child(hint)),
                    )
                    .child(
                        Button::new("export-logs")
                            .icon(IconName::FileText)
                            .label(if running { "正在导出" } else { "导出日志" })
                            .small()
                            .loading(running)
                            .disabled(running)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| {
                                    s.export_logs();
                                    cx.notify();
                                })
                            })),
                    ),
            )
            .when_some(result, |d, (err, text, path)| {
                d.child(
                    h_flex()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_sm()
                                .text_color(if err { theme.danger } else { theme.success })
                                .child(text),
                        )
                        .when_some(path, |d, p| {
                            d.child(
                                Button::new("reveal-logs")
                                    .icon(IconName::FolderOpen)
                                    .label("在文件夹中显示")
                                    .ghost()
                                    .xsmall()
                                    .on_click(move |_, _, cx| cx.reveal_path(&p)),
                            )
                        }),
                )
            })
    }
}

impl Render for MainView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let _ = window;
        let page = self.state.read(cx).page;
        let content = match page {
            Page::Devices => self.devices_page(cx),
            Page::Host => self.host_page(cx),
            Page::Settings => self.settings_page(cx),
            Page::About => self.about_page(cx),
        };
        let theme = cx.theme().clone();
        v_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .track_focus(&self.hotkey_focus)
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                let Some(slot) = this.capturing_hotkey else { return };
                let key = ev.keystroke.key.as_str();
                if matches!(key, "control" | "alt" | "shift" | "platform" | "meta") {
                    return;
                }
                if key == "escape" {
                    this.capturing_hotkey = None;
                    this.hotkey_error = None;
                    cx.notify();
                    return;
                }
                if key == "backspace" || key == "delete" {
                    this.apply_hotkey_slot(slot, 0, cx);
                    return;
                }
                if let Some(sc) = HotkeyConfig::key_from_name(key) {
                    this.apply_hotkey_slot(slot, sc, cx);
                } else {
                    this.hotkey_error = Some((slot, "仅支持 A–Z、0–9 或 F1–F12".into()));
                    cx.notify();
                }
            }))
            .child(self.title_bar(cx))
            .child(
                h_flex()
                    .flex_1()
                    .min_h(px(0.))
                    .w_full()
                    .child(self.sidebar(cx))
                    .child(
                        div()
                            .id("content")
                            .flex_1()
                            .h_full()
                            .overflow_y_scroll()
                            .child(
                                v_flex()
                                    .w_full()
                                    .max_w(px(720.))
                                    .mx_auto()
                                    .px_6()
                                    .pt_5()
                                    .pb_8()
                                    .gap_5()
                                    .child(content),
                            ),
                    ),
            )
            .child(self.status_bar(cx))
    }
}

// ---------------------------------------------------------------- small pieces

fn page_name(p: Page) -> &'static str {
    match p {
        Page::Devices => "设备",
        Page::Host => "本机",
        Page::Settings => "设置",
        Page::About => "关于",
    }
}

/// Segmented choice (a track with the picked option raised), like Zed's toggle groups.
fn segmented(
    id: &'static str,
    items: Vec<String>,
    picked: Option<usize>,
    disabled: bool,
    theme: &Theme,
    on_pick: impl Fn(&usize, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let on_pick = std::rc::Rc::new(on_pick);
    let chip = if theme.is_dark() { theme.secondary_active } else { theme.popover };
    h_flex()
        .p(px(2.))
        .gap(px(2.))
        .rounded(px(6.))
        .border_1()
        .border_color(theme.border)
        .bg(theme.muted)
        .when(disabled, |d| d.opacity(0.55))
        .children(items.into_iter().enumerate().map(|(i, label)| {
            let sel = picked == Some(i);
            let f = on_pick.clone();
            div()
                .id((id, i))
                .h(px(24.))
                .px_2p5()
                .flex()
                .items_center()
                .rounded(px(4.))
                .text_sm()
                .map(|d| {
                    if sel {
                        d.bg(chip).text_color(theme.foreground).shadow_xs()
                    } else {
                        d.text_color(theme.muted_foreground)
                    }
                })
                .when(!sel && !disabled, |d| {
                    d.cursor_pointer()
                        .hover(|d| d.text_color(theme.foreground))
                        .on_click(move |_, window, cx| f(&i, window, cx))
                })
                .child(label)
        }))
}

fn page_header(title: &'static str, desc: &'static str, action: Option<AnyElement>, theme: &Theme) -> impl IntoElement {
    h_flex()
        .justify_between()
        .items_end()
        .child(
            v_flex()
                .gap_0p5()
                .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child(title))
                .child(div().text_sm().text_color(theme.muted_foreground).child(desc)),
        )
        .children(action)
}

/// The privacy screen's picture for the 设置 page, read from the data folder (None: black).
fn privacy_preview() -> Option<Arc<Image>> {
    let bytes = std::fs::read(uulan_core::config::privacy_image_path()?).ok()?;
    let format = match uulan_core::config::picture_kind(&bytes)? {
        "png" => ImageFormat::Png,
        "jpeg" => ImageFormat::Jpeg,
        "bmp" => ImageFormat::Bmp,
        "gif" => ImageFormat::Gif,
        _ => ImageFormat::Tiff,
    };
    Some(Arc::new(Image::from_bytes(format, bytes)))
}

fn img_el(i: Arc<Image>) -> Img {
    img(ImageSource::Image(i))
}

fn section(t: &'static str, theme: &Theme) -> impl IntoElement {
    div().px_1().text_sm().font_weight(FontWeight::MEDIUM).text_color(theme.muted_foreground).child(t)
}

fn section_with_hint(t: &'static str, hint: &'static str, theme: &Theme) -> impl IntoElement {
    h_flex()
        .px_1()
        .gap_2()
        .items_baseline()
        .child(div().text_sm().font_weight(FontWeight::MEDIUM).text_color(theme.muted_foreground).child(t))
        .child(div().text_size(px(12.)).text_color(theme.muted_foreground.opacity(0.75)).child(hint))
}

/// A bordered box of rows (settings, form).
fn group(theme: &Theme) -> Div {
    v_flex().rounded(px(8.)).border_1().border_color(theme.border).bg(theme.colors.list)
}

/// A group for a list: rows get their own rounded highlight.
fn list_group(theme: &Theme) -> Div {
    group(theme).p_1().gap_px()
}

fn list_row(id: impl Into<ElementId>, selected: bool, theme: &Theme) -> Stateful<Div> {
    h_flex()
        .id(id.into())
        .gap_3()
        .px_3()
        .py_2()
        .rounded(px(6.))
        .cursor_pointer()
        .map(|d| if selected { d.bg(theme.list_active) } else { d.hover(|d| d.bg(theme.list_hover)) })
}

/// Title (and description) on the left, a control on the right; a divider above unless first.
fn setting_row(
    title: impl Into<SharedString>,
    desc: Option<SharedString>,
    control: impl IntoElement,
    first: bool,
    theme: &Theme,
) -> impl IntoElement {
    h_flex()
        .px_4()
        .py_3()
        .gap_6()
        .justify_between()
        .when(!first, |d| d.border_t_1().border_color(theme.border))
        .child(
            v_flex()
                .flex_1()
                .min_w(px(0.))
                .gap_0p5()
                .child(div().child(title.into()))
                .children(desc.map(|t| div().text_sm().text_color(theme.muted_foreground).child(t))),
        )
        .child(div().flex_none().child(control))
}

/// Label on the left (fixed width), value next to it; a divider above unless first.
fn info_row(label: &'static str, value: impl IntoElement, first: bool, theme: &Theme) -> impl IntoElement {
    h_flex()
        .px_4()
        .py_2p5()
        .gap_4()
        .when(!first, |d| d.border_t_1().border_color(theme.border))
        .child(div().w(px(LABEL_W)).flex_none().text_sm().text_color(theme.muted_foreground).child(label))
        .child(value)
}

fn form_row(label: &'static str, field: impl IntoElement, theme: &Theme) -> impl IntoElement {
    h_flex()
        .gap_4()
        .items_center()
        .child(div().w(px(LABEL_W)).flex_none().text_sm().text_color(theme.muted_foreground).child(label))
        .child(field)
}

fn dot(c: Hsla) -> impl IntoElement {
    div().size(px(7.)).flex_none().rounded_full().bg(c)
}

/// The head of a group whose setting is missing and matters (Permission::warning).
fn warning_banner(title: &'static str, detail: &'static str, theme: &Theme) -> impl IntoElement {
    h_flex()
        .items_start()
        .gap_3()
        .px_4()
        .py_3()
        .rounded_t(px(7.))
        .bg(theme.warning.opacity(0.12))
        .child(div().pt(px(2.)).child(Icon::new(IconName::TriangleAlert).text_color(theme.warning)))
        .child(
            v_flex()
                .flex_1()
                .min_w(px(0.))
                .gap_1()
                .child(div().font_weight(FontWeight::SEMIBOLD).text_color(theme.warning).child(title))
                .child(div().text_sm().text_color(theme.foreground).child(detail)),
        )
}

fn status_item(c: Hsla, text: String) -> impl IntoElement {
    h_flex().gap_1p5().child(dot(c)).child(text)
}

fn tag(text: &'static str, theme: &Theme) -> impl IntoElement {
    div()
        .px_1p5()
        .rounded(px(4.))
        .text_size(px(11.))
        .bg(theme.muted)
        .border_1()
        .border_color(theme.border)
        .text_color(theme.muted_foreground)
        .child(text)
}

fn kbd(text: String, theme: &Theme) -> impl IntoElement {
    div()
        .min_w(px(20.))
        .h(px(20.))
        .px_1p5()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(4.))
        .border_1()
        .border_color(theme.border)
        .bg(theme.muted)
        .text_size(px(12.))
        .text_color(theme.muted_foreground)
        .child(text)
}

fn card_text(title: String, sub: String, os: &'static str, online: bool, theme: &Theme) -> impl IntoElement {
    v_flex()
        .flex_1()
        .min_w(px(0.))
        .gap_0p5()
        .child(
            h_flex()
                .gap_2()
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if online { theme.foreground } else { theme.muted_foreground })
                        .child(title),
                )
                .when(!os.is_empty(), |d| d.child(tag(os, theme))),
        )
        .child(div().text_sm().text_color(theme.muted_foreground).child(sub))
}

fn format_app_version(pkg: &str, nightly_sha: Option<&str>) -> String {
    match nightly_sha.map(str::trim).filter(|s| !s.is_empty()) {
        Some(sha) => format!("{pkg}-nightly ({sha})"),
        None => pkg.to_string(),
    }
}

/// This build's version: "0.4.0", or "0.4.0-nightly (abc1234)" from CI's nightly builds.
pub(crate) fn app_version() -> String {
    format_app_version(env!("CARGO_PKG_VERSION"), option_env!("UULAN_NIGHTLY_SHA"))
}

#[cfg(test)]
mod tests {
    use super::format_app_version;

    #[test]
    fn app_version_formats_release_and_nightly() {
        assert_eq!(format_app_version("0.4.0", None), "0.4.0");
        assert_eq!(format_app_version("0.4.0", Some("")), "0.4.0");
        assert_eq!(format_app_version("0.4.0", Some("  ")), "0.4.0");
        assert_eq!(format_app_version("0.4.0", Some("c103bfa")), "0.4.0-nightly (c103bfa)");
    }
}
