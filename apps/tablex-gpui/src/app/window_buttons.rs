//! Linux: minimize and maximize in tablex's own title bars, also where the desktop shows only close.
//!
//! gpui-component's `TitleBar` takes its window buttons from the desktop's layout alone
//! (`App::button_layout`, GNOME's `button-layout`, whose default is `appmenu:close`) and has no way
//! to add one, so on a default GNOME a tablex window had no minimize and no maximize button. The
//! buttons the layout leaves out are drawn here as the bar's last child, which sits right before the
//! bar's own controls, and look and act like `TitleBar`'s (its `WindowControl`). A layout that has
//! them already gets nothing extra.

use gpui::{App, Window};
#[cfg(target_os = "linux")]
use gpui::{div, InteractiveElement as _, IntoElement as _, MouseButton, ParentElement as _, StatefulInteractiveElement as _, Styled as _, WindowButton, WindowButtonLayout};
#[cfg(target_os = "linux")]
use gpui_component::{ActiveTheme as _, Icon, IconName, Sizable as _, TITLE_BAR_HEIGHT};

#[cfg(target_os = "linux")]
/// The buttons of `layout` that are not on either side, in the order they go before close: minimize,
/// then maximize. Only those the window supports.
pub(in crate::app) fn missing_buttons(layout: &WindowButtonLayout, supported: gpui::WindowControls) -> Vec<WindowButton> {
    let shown = |wanted: WindowButton| layout.left.iter().chain(layout.right.iter()).any(|button| *button == Some(wanted));
    [(WindowButton::Minimize, supported.minimize), (WindowButton::Maximize, supported.maximize)]
        .into_iter()
        .filter(|(button, ok)| *ok && !shown(*button))
        .map(|(button, _)| button)
        .collect()
}

/// Elsewhere the platform draws the window's buttons.
#[cfg(not(target_os = "linux"))]
pub(in crate::app) fn extra_window_buttons(_: &Window, _: &App) -> Option<gpui::AnyElement> {
    None
}

/// The missing buttons of this window's title bar, or `None` when nothing is missing.
#[cfg(target_os = "linux")]
pub(in crate::app) fn extra_window_buttons(window: &Window, cx: &App) -> Option<gpui::AnyElement> {
    let layout = cx.button_layout().unwrap_or_else(WindowButtonLayout::linux_default);
    let buttons = missing_buttons(&layout, window.window_controls());
    if buttons.is_empty() {
        return None;
    }
    let maximized = window.is_maximized();
    let theme = cx.theme();
    let (hover_bg, hover_fg, active_bg, fg) = (theme.secondary_hover, theme.secondary_foreground, theme.secondary_active, theme.foreground);
    Some(div().h_full().flex().flex_shrink_0().children(buttons.into_iter().map(move |button| {
        let (id, icon) = match button {
            WindowButton::Minimize => ("window-minimize", IconName::WindowMinimize),
            _ if maximized => ("window-maximize", IconName::WindowRestore),
            _ => ("window-maximize", IconName::WindowMaximize),
        };
        div()
            .id(id)
            .debug_selector(move || id.into())
            .flex()
            .w(TITLE_BAR_HEIGHT)
            .h_full()
            .flex_shrink_0()
            .justify_center()
            .items_center()
            .text_color(fg)
            .hover(move |style| style.bg(hover_bg).text_color(hover_fg))
            .active(move |style| style.bg(active_bg).text_color(hover_fg))
            // The press must not start the bar's window move.
            .on_mouse_down(MouseButton::Left, |_, window, cx| {
                window.prevent_default();
                cx.stop_propagation();
            })
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                match button {
                    WindowButton::Minimize => window.minimize_window(),
                    _ => window.zoom_window(),
                }
            })
            .child(Icon::new(icon).small())
    })).into_any_element())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    fn controls(minimize: bool, maximize: bool) -> gpui::WindowControls {
        gpui::WindowControls { minimize, maximize, ..Default::default() }
    }

    #[test]
    fn the_buttons_a_close_only_layout_leaves_out_are_added_in_order_and_none_twice() {
        let close_only = WindowButtonLayout::parse("appmenu:close").unwrap();
        assert_eq!(missing_buttons(&close_only, controls(true, true)), vec![WindowButton::Minimize, WindowButton::Maximize]);
        assert_eq!(missing_buttons(&WindowButtonLayout::linux_default(), controls(true, true)), vec![], "the desktop shows them already");
        let left = WindowButtonLayout::parse("close,minimize:").unwrap();
        assert_eq!(missing_buttons(&left, controls(true, true)), vec![WindowButton::Maximize], "on either side counts");
        assert_eq!(missing_buttons(&close_only, controls(false, true)), vec![WindowButton::Maximize], "only what the window supports");
    }
}
