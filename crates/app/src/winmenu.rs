//! The data behind the right-click menu of the download list, when the
//! menu is shown as a real Windows menu: it floats on its own (never cut
//! by the edge of the program's window) and takes the dark or light look
//! of the program. This module holds the model the program builds — a
//! Vec of Item — plus labels(), which hands the text of the real entries
//! to whatever shows them, plus show_popup(), the real Windows popup.
//! The list today shows its own in-window menu (part of the program's
//! look); switching it to show_popup is a one-call change in the list's
//! context handler.
//!
//! A separator is an item with id 0: it is drawn as a line and never
//! reaches the labels, and a click can never carry its id.

#![allow(dead_code)]

/// One line of the menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// What a click on this line reports back; 0 means a separator.
    pub id: u32,
    /// The text of the line (empty for a separator).
    pub label: String,
    /// A line that is not enabled is greyed and cannot be clicked.
    pub enabled: bool,
    /// A checked line carries a tick.
    pub checked: bool,
}

impl Item {
    /// A normal, clickable line.
    pub fn new(id: u32, label: impl Into<String>) -> Self {
        Item {
            id,
            label: label.into(),
            enabled: true,
            checked: false,
        }
    }

    /// The line between groups of entries: id 0, no text.
    pub fn separator() -> Self {
        Item {
            id: 0,
            label: String::new(),
            enabled: false,
            checked: false,
        }
    }

    /// Grey the line out (or make it clickable again).
    pub fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }

    /// Give the line a tick (or take it away).
    pub fn checked(mut self, on: bool) -> Self {
        self.checked = on;
        self
    }
}

/// The (id, text) of every real entry, in menu order, without the
/// separators: what a native popup needs to build itself, and all a
/// click handler ever has to look an entry up by.
pub fn labels(items: &[Item]) -> Vec<(u32, String)> {
    items
        .iter()
        .filter(|i| i.id != 0)
        .map(|i| (i.id, i.label.clone()))
        .collect()
}

/// Show `items` as a real Windows popup menu at screen position (x, y),
/// owned by `hwnd` (a window handle of this program), and return the id
/// of the entry the user picked — None when the menu was dismissed
/// without a pick. Blocking: call it from the UI thread, as Windows
/// expects of a popup's owner.
#[cfg(windows)]
pub fn show_popup(hwnd: *mut std::ffi::c_void, x: i32, y: i32, items: &[Item]) -> Option<u32> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, DestroyMenu, TrackPopupMenu, MF_CHECKED, MF_GRAYED,
        MF_SEPARATOR, MF_STRING, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    };
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return None;
        }
        for item in items {
            if item.id == 0 {
                AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
                continue;
            }
            let mut flags = MF_STRING;
            if !item.enabled {
                flags |= MF_GRAYED;
            }
            if item.checked {
                flags |= MF_CHECKED;
            }
            let wide: Vec<u16> = std::ffi::OsStr::new(&item.label)
                .encode_wide()
                .chain(Some(0))
                .collect();
            AppendMenuW(menu, flags, item.id as usize, wide.as_ptr());
        }
        let picked = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON,
            x,
            y,
            0,
            hwnd as HWND,
            std::ptr::null(),
        );
        DestroyMenu(menu);
        if picked > 0 {
            Some(picked as u32)
        } else {
            None
        }
    }
}

/// Off Windows there is no native popup to show.
#[cfg(not(windows))]
pub fn show_popup(_hwnd: *mut std::ffi::c_void, _x: i32, _y: i32, _items: &[Item]) -> Option<u32> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_item_is_enabled_and_unchecked() {
        let it = Item::new(7, "Open folder");
        assert_eq!(it.id, 7);
        assert_eq!(it.label, "Open folder");
        assert!(it.enabled);
        assert!(!it.checked);
    }

    #[test]
    fn separator_has_id_zero_and_no_label() {
        let it = Item::separator();
        assert_eq!(it.id, 0);
        assert!(it.label.is_empty());
    }

    #[test]
    fn builders_flip_the_flags_and_keep_the_rest() {
        let it = Item::new(3, "Pause").enabled(false).checked(true);
        assert_eq!(it.id, 3);
        assert_eq!(it.label, "Pause");
        assert!(!it.enabled);
        assert!(it.checked);
        let it = Item::new(4, "Resume").checked(true).checked(false);
        assert!(!it.checked);
        assert!(it.enabled);
    }

    #[test]
    fn labels_skip_separators_and_keep_order() {
        let items = vec![
            Item::new(1, "Open"),
            Item::separator(),
            Item::new(2, "Pause").enabled(false),
            Item::separator(),
            Item::new(9, "Remove").checked(true),
        ];
        assert_eq!(
            labels(&items),
            vec![
                (1, "Open".to_string()),
                (2, "Pause".to_string()),
                (9, "Remove".to_string()),
            ]
        );
    }

    #[test]
    fn labels_of_nothing_and_of_only_separators() {
        assert!(labels(&[]).is_empty());
        assert!(labels(&[Item::separator(), Item::separator()]).is_empty());
    }
}
