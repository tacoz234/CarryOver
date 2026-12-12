//! The same popup page and commands on Windows and Linux.
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::Panel;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::Panel;

/// A request from the panel.
#[derive(serde::Deserialize)]
#[serde(tag = "cmd", rename_all = "camelCase")]
pub enum Request {
    Ready,
    /// The page's height, to fit the panel to.
    Size {
        height: f64,
    },
    /// Open the main window at a tab.
    Open {
        tab: String,
    },
    Pause {
        on: bool,
    },
    CheckUpdate,
    InstallUpdate,
    Hide,
    Quit,
}

/// The main window's tab for a name from the page.
pub fn tab(name: &str) -> &'static str {
    match name {
        "add" => "add",
        "settings" => "settings",
        "recent" => "recent",
        _ => "devices",
    }
}

/// Clamp page supplied panel dimensions to finite, usable bounds.
pub(crate) fn panel_height(height: f64) -> f64 {
    if height.is_finite() {
        height.clamp(120.0, 720.0)
    } else {
        420.0
    }
}

/// Position the Windows panel relative to its tray icon, keeping it inside
/// the monitor even when the panel is wider or taller than the usable area.
pub(crate) fn windows_position(
    anchor: (f64, f64, f64, f64),
    screen: (f64, f64, f64, f64),
    size: (f64, f64),
    gap: f64,
) -> (f64, f64) {
    let (x, y, anchor_width, anchor_height) = anchor;
    let (left, top, screen_width, screen_height) = screen;
    let gap = if gap.is_finite() { gap.max(0.0) } else { 0.0 };
    let width = if size.0.is_finite() { size.0.max(0.0) } else { 0.0 };
    let height = if size.1.is_finite() { size.1.max(0.0) } else { 0.0 };
    let left_bound = left + gap;
    let right_bound = (left + screen_width - width - gap).max(left_bound);
    let center = x + anchor_width / 2.0;
    let px = (center - width / 2.0).clamp(left_bound, right_bound);
    let py = if y > top + screen_height / 2.0 {
        y - height - gap
    } else {
        y + anchor_height + gap
    };
    let top_bound = top + gap;
    let bottom_bound = (top + screen_height - height - gap).max(top_bound);
    (px, py.clamp(top_bound, bottom_bound))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn popup_commands_and_tabs_are_shared() {
        for request in [
            r#"{"cmd":"ready"}"#,
            r#"{"cmd":"pause","on":true}"#,
            r#"{"cmd":"size","height":350}"#,
            r#"{"cmd":"open","tab":"recent"}"#,
            r#"{"cmd":"checkUpdate"}"#,
            r#"{"cmd":"installUpdate"}"#,
            r#"{"cmd":"hide"}"#,
            r#"{"cmd":"quit"}"#,
        ] {
            assert!(
                serde_json::from_str::<Request>(request).is_ok(),
                "{request}"
            );
        }
        assert_eq!(tab("recent"), "recent");
        assert_eq!(tab("untrusted"), "devices");
    }

    #[test]
    fn windows_panel_position_handles_narrow_and_normal_screens() {
        assert_eq!(
            windows_position(
                (50., 20., 20., 20.),
                (0., 0., 100., 500.),
                (340., 200.),
                12.
            ),
            (12., 52.)
        );
        assert_eq!(
            windows_position(
                (500., 20., 20., 20.),
                (0., 0., 1000., 800.),
                (340., 200.),
                12.
            ),
            (340., 52.)
        );
    }

    #[test]
    fn panel_height_rejects_non_finite_page_values() {
        assert_eq!(panel_height(f64::NAN), 420.0);
        assert_eq!(panel_height(f64::INFINITY), 420.0);
        assert_eq!(panel_height(f64::NEG_INFINITY), 420.0);
        assert_eq!(panel_height(900.0), 720.0);
    }
}
