//! Native macOS menu bar: application, File, Edit, View and Window menus.
//! Edit items reuse the text-input actions so search and other fields keep
//! the usual Cut / Copy / Paste / Undo shortcuts.
use crate::ui::app::{self, AppHandle, Route};
use gpui_kit::component::input::{Copy, Cut, Paste, Redo, SelectAll, Undo};
use gpui_kit::*;

actions!(
    rusttube,
    [
        OpenSettings,
        Hide,
        HideOthers,
        ShowAll,
        Quit,
        NewTab,
        CloseTab,
        CloseWindow,
        Reload,
        ToggleFullScreen,
        Minimize,
        Zoom,
    ]
);

/// Registers menu actions, key bindings and the native menu bar.
pub fn init(cx: &mut App) {
    cx.on_action(|_: &OpenSettings, cx| {
        with_main_window(cx, |window, cx| {
            // Cmd is still down while the shortcut fires; `navigate` would open a new tab.
            app::navigate_in_current_tab(Route::Settings, window, cx);
        });
    });
    cx.on_action(|_: &Hide, cx| cx.hide());
    cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
    cx.on_action(|_: &ShowAll, cx| cx.unhide_other_apps());
    cx.on_action(|_: &Quit, cx| cx.quit());
    cx.on_action(|_: &NewTab, cx| {
        with_main_app(cx, |app, window, cx| {
            app.new_tab(Route::Home, true, window, cx)
        });
    });
    cx.on_action(|_: &CloseTab, cx| {
        with_main_app(cx, |app, window, cx| app.close_active_tab(window, cx));
    });
    cx.on_action(|_: &CloseWindow, cx| {
        with_main_window(cx, |window, cx| {
            crate::save_window_bounds(window, cx);
            window.remove_window();
        });
    });
    cx.on_action(|_: &Reload, cx| {
        with_main_app(cx, |app, window, cx| app.refresh(window, cx));
    });
    cx.on_action(|_: &ToggleFullScreen, cx| {
        with_main_window(cx, |window, cx| app::toggle_fullscreen(window, cx));
    });
    cx.on_action(|_: &Minimize, cx| {
        with_main_window(cx, |window, _| window.minimize_window());
    });
    cx.on_action(|_: &Zoom, cx| {
        with_main_window(cx, |window, _| window.zoom_window());
    });
    // Keep Edit items available when no field is focused; focused inputs still
    // handle these actions first.
    cx.on_action(|_: &Undo, _: &mut App| {});
    cx.on_action(|_: &Redo, _: &mut App| {});
    cx.on_action(|_: &Cut, _: &mut App| {});
    cx.on_action(|_: &Copy, _: &mut App| {});
    cx.on_action(|_: &Paste, _: &mut App| {});
    cx.on_action(|_: &SelectAll, _: &mut App| {});

    cx.bind_keys([
        KeyBinding::new("cmd-,", OpenSettings, None),
        KeyBinding::new("cmd-h", Hide, None),
        KeyBinding::new("alt-cmd-h", HideOthers, None),
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new("cmd-t", NewTab, None),
        KeyBinding::new("cmd-w", CloseTab, None),
        KeyBinding::new("cmd-shift-w", CloseWindow, None),
        // Same actions as the input fields, bound without a key context so the
        // menu bar can show the shortcuts. Focused inputs still handle them.
        KeyBinding::new("cmd-z", Undo, None),
        KeyBinding::new("cmd-shift-z", Redo, None),
        KeyBinding::new("cmd-x", Cut, None),
        KeyBinding::new("cmd-c", Copy, None),
        KeyBinding::new("cmd-v", Paste, None),
        KeyBinding::new("cmd-a", SelectAll, None),
        KeyBinding::new("cmd-r", Reload, None),
        KeyBinding::new("ctrl-cmd-f", ToggleFullScreen, None),
        KeyBinding::new("cmd-m", Minimize, None),
    ]);

    cx.set_menus(menus());
}

fn menus() -> Vec<Menu> {
    vec![
        Menu::new("RustTube").items([
            MenuItem::action("Settings...", OpenSettings),
            MenuItem::separator(),
            MenuItem::action("Hide RustTube", Hide),
            MenuItem::action("Hide Others", HideOthers),
            MenuItem::action("Show All", ShowAll),
            MenuItem::separator(),
            MenuItem::action("Quit RustTube", Quit),
        ]),
        Menu::new("File").items([
            MenuItem::action("New Tab", NewTab),
            MenuItem::action("Close Tab", CloseTab),
            MenuItem::action("Close Window", CloseWindow),
        ]),
        Menu::new("Edit").items([
            MenuItem::os_action("Undo", Undo, OsAction::Undo),
            MenuItem::os_action("Redo", Redo, OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action("Cut", Cut, OsAction::Cut),
            MenuItem::os_action("Copy", Copy, OsAction::Copy),
            MenuItem::os_action("Paste", Paste, OsAction::Paste),
            MenuItem::separator(),
            MenuItem::os_action("Select All", SelectAll, OsAction::SelectAll),
        ]),
        Menu::new("View").items([
            MenuItem::action("Reload", Reload),
            MenuItem::action("Toggle Full Screen", ToggleFullScreen),
        ]),
        Menu::new("Window").items([
            MenuItem::action("Minimize", Minimize),
            MenuItem::action("Zoom", Zoom),
        ]),
    ]
}

fn with_main_window(cx: &mut App, f: impl FnOnce(&mut Window, &mut App) + 'static) {
    // Menu and shortcut actions run while GPUI is already updating the window,
    // and a nested window update is dropped. Run after that update finishes.
    cx.defer(move |cx| {
        let Some(window) = crate::ui::pip::main_window(cx) else {
            return;
        };
        let _ = window.update(cx, |_, window, cx| {
            app::restore_window(window);
            window.activate_window();
            f(window, cx);
        });
    });
}

fn with_main_app(
    cx: &mut App,
    f: impl FnOnce(&mut app::AppView, &mut Window, &mut Context<app::AppView>) + 'static,
) {
    with_main_window(cx, move |window, cx| {
        let Some(app) = cx.try_global::<AppHandle>().and_then(|h| h.0.upgrade()) else {
            return;
        };
        app.update(cx, |app, cx| f(app, window, cx));
    });
}
