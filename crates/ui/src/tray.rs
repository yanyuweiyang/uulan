//! Tray (Windows) icon: open the window, toggle hosting, copy address and
//! password, end the current session, quit; and download a newer version when there is one.

use crate::state::{AppState, Msg, TrayCmd};
use gpui_kit::*;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

fn icon(badge: bool) -> Option<Icon> {
    let (size, px) = (32, crate::icon::rgba(32, badge));
    Icon::from_rgba(px, size, size).ok()
}

pub fn install(state: &Entity<AppState>, cx: &mut App) {
    let s = state.read(cx);
    let host_supported = s.host_supported();
    let tx = s.sender();

    let show = MenuItem::new("打开 uulan", true, None);
    let host = CheckMenuItem::new("允许被控", host_supported, s.host_on, None);
    let copy = MenuItem::new("复制本机地址和密码", host_supported, None);
    let disconnect = MenuItem::new("断开当前会话", false, None);
    let quit = MenuItem::new("退出 uulan", true, None);
    // On top of the menu while the host lacks something that breaks everyday use (Windows: no
    // system service, not run as administrator); opens 本机, which says what to do.
    let warning = MenuItem::new("", true, None);
    // Right under 打开 uulan while a newer version is offered (AppState::update_offer).
    let update = MenuItem::new("", true, None);
    let menu = Menu::new();
    let sep1 = PredefinedMenuItem::separator();
    let sep2 = PredefinedMenuItem::separator();
    if menu.append_items(&[&show, &sep1, &host, &copy, &disconnect, &sep2, &quit]).is_err() {
        return;
    }
    let builder = TrayIconBuilder::new()
        .with_menu(Box::new(menu.clone()))
        .with_menu_on_left_click(false)
        .with_tooltip("uulan")
        .with_icon(icon(false).expect("tray icon"));
    let tray = match builder.build() {
        Ok(t) => t,
        Err(e) => {
            eprintln!("tray icon: {e}");
            return;
        }
    };

    let ids = [
        (show.id().clone(), TrayCmd::ShowWindow),
        (warning.id().clone(), TrayCmd::ShowHost),
        (update.id().clone(), TrayCmd::OpenUpdate),
        (host.id().clone(), TrayCmd::ToggleHost),
        (copy.id().clone(), TrayCmd::CopyHostInfo),
        (disconnect.id().clone(), TrayCmd::Disconnect),
        (quit.id().clone(), TrayCmd::Quit),
    ];
    let menu_tx = tx.clone();
    MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |e: MenuEvent| {
        if let Some((_, c)) = ids.iter().find(|(id, _)| *id == e.id) {
            let _ = menu_tx.unbounded_send(Msg::Tray(*c));
        }
    })));
    TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| match e {
        TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. }
        | TrayIconEvent::DoubleClick { button: MouseButton::Left, .. } => {
            let _ = tx.unbounded_send(Msg::Tray(TrayCmd::ShowWindow));
        }
        _ => {}
    }));

    // Keep the menu in step with the state; the tray lives as long as this observer.
    let mut badge = false;
    let mut warned: Option<&'static str> = None;
    let mut offered: Option<String> = None;
    cx.observe(state, move |state, cx| {
        let s = state.read(cx);
        let offer = s.update_offer().map(|u| u.label());
        if offer != offered {
            if offered.is_some() {
                let _ = menu.remove(&update);
            }
            if let Some(v) = &offer {
                update.set_text(format!("更新到 {v}…"));
                let at = menu.items().iter().position(|i| i.id() == show.id()).map_or(0, |i| i + 1);
                let _ = menu.insert(&update, at);
            }
            offered = offer;
        }
        let warn = s.host_warning().map(|w| w.short);
        if warn != warned {
            if warned.is_some() {
                let _ = menu.remove(&warning);
            }
            if let Some(t) = warn {
                warning.set_text(format!("⚠ {t}…"));
                let _ = menu.insert(&warning, 0);
            }
            warned = warn;
        }
        host.set_checked(s.host_on);
        disconnect.set_enabled(s.running.is_some() || s.host_peer.is_some());
        let controlled = s.host_peer.is_some();
        let tip = match (&s.running, &s.host_peer) {
            (Some(r), _) => format!("uulan · 正在控制 {}", r.addr),
            (None, Some(p)) => format!("uulan · 被控中 {p}"),
            (None, None) if s.host_on => "uulan · 允许被控".to_string(),
            _ => "uulan".to_string(),
        };
        let tip = match warn {
            Some(w) => format!("{tip}\n⚠ {w}"),
            None => tip,
        };
        let _ = tray.set_tooltip(Some(tip));
        if controlled != badge {
            badge = controlled;
            let _ = tray.set_icon(icon(badge));
        }
    })
    .detach();
}
