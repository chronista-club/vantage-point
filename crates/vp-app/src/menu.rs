use muda::MenuId;

/// Tray menu クリックの判別に使う識別子群。
///
/// アプリ本体のメニューバーは GPUI (`crate::ui::bind_shell_keys` の `cx.set_menus`) が管理するため、
/// ここでは AppKit (`NSMenu` / `NSApplication`) に触れる `muda::Menu` を構築せず純粋な `MenuId` だけを定義する。
pub struct MenuIds {
    pub quit: MenuId,
    pub new_window: MenuId,
}

impl MenuIds {
    pub fn new() -> Self {
        Self {
            quit: MenuId::new("vp.quit"),
            new_window: MenuId::new("vp.new_window"),
        }
    }
}

impl Default for MenuIds {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_ids_are_distinct_and_non_empty() {
        let ids = MenuIds::new();
        assert!(!ids.quit.0.is_empty());
        assert!(!ids.new_window.0.is_empty());
        assert_ne!(ids.quit, ids.new_window);

        let default_ids = MenuIds::default();
        assert_eq!(ids.quit, default_ids.quit);
        assert_eq!(ids.new_window, default_ids.new_window);
    }
}
