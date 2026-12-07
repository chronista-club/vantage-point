//! tray-icon — 常駐トレイアイコン（engine usage meter）。
//! `set_title` の文字は macOS / Linux のみ（tray-icon は Windows 非対応で、icon とメニューだけになる）。

use tray_icon::menu::{Menu as TrayMenu, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{TrayIcon, TrayIconBuilder};

use crate::usage::UsageSnapshot;

const USAGE_ENGINES: [&str; 5] = ["claude", "codex", "agy", "grok", "muse"];

fn tray_icon_image() -> tray_icon::Icon {
    if let Some((rgba, w, h)) = crate::icon::icon_rgba(32)
        && let Ok(icon) = tray_icon::Icon::from_rgba(rgba, w, h)
    {
        return icon;
    }
    tracing::warn!(target: "vp_app::tray", "tray icon の生成に失敗 — 透明アイコンで継続");
    tray_icon::Icon::from_rgba(vec![0u8, 0, 0, 0], 1, 1).expect("1x1 icon")
}

pub struct Tray {
    icon: TrayIcon,
    usage_items: Vec<(&'static str, MenuItem)>,
    pub refresh_usage_id: MenuId,
}

impl Tray {
    pub fn apply_usage(&self, snapshot: &UsageSnapshot) {
        self.icon.set_title(crate::usage::tray_title(snapshot));
        let offset = *chrono::Local::now().offset();
        for (engine, item) in &self.usage_items {
            let text = match snapshot.engines.iter().find(|e| e.engine == *engine) {
                Some(usage) => crate::usage::tray_line(usage, offset),
                None => format!("{} — (Refresh で取得)", crate::usage::display_name(engine)),
            };
            item.set_text(text);
        }
    }
}

pub fn build_tray(ids: &crate::menu::MenuIds) -> anyhow::Result<Tray> {
    let menu = TrayMenu::new();
    let mut usage_items = Vec::new();
    for engine in USAGE_ENGINES {
        let item = MenuItem::new(
            format!("{} — …", crate::usage::display_name(engine)),
            false,
            None,
        );
        menu.append(&item)?;
        usage_items.push((engine, item));
    }
    let refresh = MenuItem::new("Refresh Usage", true, None);
    menu.append(&refresh)?;
    menu.append(&PredefinedMenuItem::separator())?;
    let quit = MenuItem::with_id(ids.quit.clone(), "Quit Vantage Point", true, None);
    let new_window = MenuItem::with_id(ids.new_window.clone(), "New Window", true, None);
    menu.append(&new_window)?;
    menu.append(&quit)?;

    let icon = TrayIconBuilder::new()
        .with_tooltip("Vantage Point")
        .with_icon(tray_icon_image())
        .with_menu(Box::new(menu))
        .build()?;

    Ok(Tray {
        icon,
        usage_items,
        refresh_usage_id: refresh.id().clone(),
    })
}
