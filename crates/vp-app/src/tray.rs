//! tray-icon — 常駐トレイアイコン（engine usage meter）。
//! `set_title` の文字は macOS / Linux のみ（tray-icon は Windows 非対応で、icon とメニューだけになる）。

use tray_icon::menu::{Menu as TrayMenu, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{TrayIcon, TrayIconBuilder};

use crate::pane::NewPanePrefs;
use crate::usage::{USAGE_ENGINES, UsageSnapshot};
use std::cell::RefCell;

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
    menu: TrayMenu,
    prefs: RefCell<Option<NewPanePrefs>>,
    usage_items: RefCell<Vec<MenuItem>>,
    pub refresh_usage_id: MenuId,
}

impl Tray {
    pub(crate) fn apply_prefs(&self, prefs: &NewPanePrefs, snapshot: Option<&UsageSnapshot>) {
        if self.prefs.borrow().as_ref() == Some(prefs) {
            return;
        }
        self.prefs.replace(Some(prefs.clone()));
        self.apply_usage(snapshot.unwrap_or(&UsageSnapshot::default()));
    }

    pub fn apply_usage(&self, snapshot: &UsageSnapshot) {
        let rows = crate::usage::usage_rows(snapshot, self.prefs.borrow().as_ref());
        // macOS の tray-icon は None で前のタイトルを消さないため、空文字も渡す。
        self.icon
            .set_title(Some(crate::usage::visible_title(&rows)));
        let offset = *chrono::Local::now().offset();
        let mut items = self.usage_items.borrow_mut();
        // 使用率の行だけを増減し、Refresh 以降のメニューと ID を保つ。
        while items.len() > rows.len() {
            if let Err(error) = self.menu.remove(items.last().unwrap()) {
                tracing::warn!(%error, "使用率の行を削除できませんでした");
                break;
            }
            items.pop();
        }
        for (index, (engine, usage)) in rows.into_iter().enumerate() {
            let text = match usage {
                Some(usage) => crate::usage::tray_line(usage, offset),
                None => format!("{} — (Refresh で取得)", crate::usage::display_name(engine)),
            };
            if let Some(item) = items.get(index) {
                item.set_text(text);
            } else {
                let item = MenuItem::new(text, false, None);
                if let Err(error) = self.menu.insert(&item, index) {
                    tracing::warn!(%error, "使用率の行を追加できませんでした");
                    break;
                }
                items.push(item);
            }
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
        usage_items.push(item);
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
        .with_menu(Box::new(menu.clone()))
        .build()?;

    Ok(Tray {
        icon,
        menu,
        prefs: RefCell::new(None),
        usage_items: RefCell::new(usage_items),
        refresh_usage_id: refresh.id().clone(),
    })
}
