use muda::{
    Menu, MenuId, MenuItem, PredefinedMenuItem, Submenu,
    accelerator::{Accelerator, Code, Modifiers},
};

pub struct MenuIds {
    pub quit: MenuId,
    pub new_window: MenuId,
    pub open_file: MenuId,
    pub open_devtools: MenuId,
    pub reload_webview: MenuId,
}

pub struct MenuHandles {
    pub menu: Menu,
    pub open_devtools_item: MenuItem,
    pub reload_webview_item: MenuItem,
    pub ids: MenuIds,
}

pub fn build_menu_bar(initial_dev_mode: bool) -> MenuHandles {
    let menu = Menu::new();

    let quit_item = MenuItem::new(
        "Quit Vantage Point",
        true,
        Some(Accelerator::new(Some(Modifiers::SUPER), Code::KeyQ)),
    );

    let app_menu = Submenu::with_items(
        "Vantage Point",
        true,
        &[
            &PredefinedMenuItem::about(Some("About Vantage Point"), None),
            &PredefinedMenuItem::separator(),
            &quit_item,
        ],
    )
    .expect("Failed to build App menu");

    let new_window_item = MenuItem::new(
        "New Window",
        true,
        Some(Accelerator::new(Some(Modifiers::SUPER), Code::KeyN)),
    );
    let open_file_item = MenuItem::new("Code Browser  (⌘ hold f)", true, None);
    let file_menu = Submenu::with_items(
        "File",
        true,
        &[
            &new_window_item,
            &open_file_item,
            &PredefinedMenuItem::separator(),
            &PredefinedMenuItem::close_window(Some("Close Window")),
        ],
    )
    .expect("Failed to build File menu");

    let edit_menu = Submenu::with_items(
        "Edit",
        true,
        &[
            &PredefinedMenuItem::undo(None),
            &PredefinedMenuItem::redo(None),
            &PredefinedMenuItem::separator(),
            &PredefinedMenuItem::cut(None),
            &PredefinedMenuItem::copy(None),
            &PredefinedMenuItem::paste(None),
            &PredefinedMenuItem::separator(),
            &PredefinedMenuItem::select_all(None),
        ],
    )
    .expect("Failed to build Edit menu");

    let open_devtools_item = MenuItem::new("Open Developer Tools", initial_dev_mode, None);
    // disabled の間は accelerator も発火しないので、一般 user の Cmd+R（terminal 入力等）を奪わない。
    let reload_webview_item = MenuItem::new(
        "Reload WebView",
        initial_dev_mode,
        Some(Accelerator::new(Some(Modifiers::SUPER), Code::KeyR)),
    );
    let view_menu = Submenu::new("View", true);
    view_menu
        .append(&open_devtools_item)
        .expect("append Open Developer Tools");
    view_menu
        .append(&reload_webview_item)
        .expect("append Reload WebView");

    menu.append(&app_menu).expect("append App menu");
    menu.append(&file_menu).expect("append File menu");
    menu.append(&edit_menu).expect("append Edit menu");
    menu.append(&view_menu).expect("append View menu");

    let ids = MenuIds {
        quit: quit_item.id().clone(),
        new_window: new_window_item.id().clone(),
        open_file: open_file_item.id().clone(),
        open_devtools: open_devtools_item.id().clone(),
        reload_webview: reload_webview_item.id().clone(),
    };

    MenuHandles {
        menu,
        open_devtools_item,
        reload_webview_item,
        ids,
    }
}
