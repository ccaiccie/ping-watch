//! Icon in the notification area (system tray): a left click brings the window back, the right-click menu shows it
//! or exits. Always shown for now; settings come later. The menu is drawn by Windows in the app's theme
//! ([`Tray::set_dark`]).

use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};

use eframe::egui;
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::{PCSTR, w};

/// Command-line option: start with the window hidden to the tray (how Windows starts Ping Watch at sign-in).
pub const START_OPTION: &str = "--tray";

/// Takes [`START_OPTION`] out of `args`; returns whether it was there.
pub fn take_start_option(args: &mut Vec<String>) -> bool {
    let count = args.len();
    args.retain(|arg| arg != START_OPTION);
    args.len() != count
}

/// What the user asked for through the tray icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    /// Restore and focus the window.
    Show,
    /// Quit the app.
    Exit,
}

/// Error creating the tray icon.
#[derive(Debug, thiserror::Error)]
pub enum TrayError {
    /// The icon image is unusable.
    #[error("tray icon image: {0}")]
    Image(String),
    /// The menu couldn't be built.
    #[error("tray menu: {0}")]
    Menu(#[from] tray_icon::menu::Error),
    /// Windows refused the icon.
    #[error("tray icon: {0}")]
    Icon(#[from] tray_icon::Error),
}

/// The tray icon; removed from the tray when dropped.
pub struct Tray {
    /// Keeps the icon in the tray.
    _icon: TrayIcon,
    /// The menu's "Show" item, relabeled when the language changes.
    show: MenuItem,
    /// The menu's "Exit" item.
    exit: MenuItem,
    /// Commands from the icon and its menu, sent by the event handlers.
    commands: Receiver<TrayCommand>,
    /// Switches the menu between dark and light; `None` if this Windows lacks it.
    menu_theme: Option<MenuTheme>,
    /// Whether the menu was last made dark; `None` before the first [`Tray::set_dark`].
    dark: Option<bool>,
}

impl std::fmt::Debug for Tray {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Tray").finish_non_exhaustive()
    }
}

impl Tray {
    /// Puts the icon (`png`, the app icon) into the tray with `tooltip`. Clicks wake `ctx`, so they are handled
    /// even while the window is minimized or hidden. Must run on the thread of the window's event loop.
    ///
    /// # Errors
    ///
    /// [`TrayError`] if the image, the menu or the icon can't be created.
    pub fn new(ctx: &egui::Context, png: &[u8], tooltip: &str) -> Result<Self, TrayError> {
        let image = eframe::icon_data::from_png_bytes(png).map_err(|error| TrayError::Image(error.to_string()))?;
        let icon = Icon::from_rgba(image.rgba, image.width, image.height)
            .map_err(|error| TrayError::Image(error.to_string()))?;

        let show = MenuItem::new(format!("Show {tooltip}"), true, None);
        let exit = MenuItem::new("Exit", true, None);
        let menu = Menu::with_items(&[&show, &PredefinedMenuItem::separator(), &exit])?;
        let tray = TrayIconBuilder::new()
            .with_icon(icon)
            .with_tooltip(tooltip)
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .build()?;

        let (sender, commands) = mpsc::channel();
        let click_sender = sender.clone();
        let click_ctx = ctx.clone();
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                forward(&click_sender, &click_ctx, TrayCommand::Show);
            }
        }));
        let (show_id, exit_id): (MenuId, MenuId) = (show.id().clone(), exit.id().clone());
        let menu_ctx = ctx.clone();
        MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
            if event.id == show_id {
                forward(&sender, &menu_ctx, TrayCommand::Show);
            } else if event.id == exit_id {
                forward(&sender, &menu_ctx, TrayCommand::Exit);
            }
        })));
        Ok(Self { _icon: tray, show, exit, commands, menu_theme: MenuTheme::load(), dark: None })
    }

    /// Makes the menu dark or light, as the window is drawn; does nothing if it already is.
    pub fn set_dark(&mut self, dark: bool) {
        if self.dark == Some(dark) {
            return;
        }
        self.dark = Some(dark);
        if let Some(menu_theme) = &self.menu_theme {
            menu_theme.set(dark);
        }
    }

    /// Relabels the menu (after a language change).
    pub fn set_labels(&self, show: &str, exit: &str) {
        self.show.set_text(show);
        self.exit.set_text(exit);
    }

    /// The next command from the tray, if any.
    pub fn poll(&self) -> Option<TrayCommand> {
        self.commands.try_recv().ok()
    }
}

/// Queues `command` and wakes the UI so it gets handled at once.
fn forward(sender: &mpsc::Sender<TrayCommand>, ctx: &egui::Context, command: TrayCommand) {
    if sender.send(command).is_ok() {
        ctx.request_repaint();
    }
}

/// `SetPreferredAppMode`: the theme of the process's popup menus (`uxtheme.dll` ordinal 135, Windows 10 1903+).
type SetPreferredAppMode = unsafe extern "system" fn(mode: i32) -> i32;
/// `FlushMenuThemes`: makes the next menu use the mode just set (`uxtheme.dll` ordinal 136).
type FlushMenuThemes = unsafe extern "system" fn();

/// `PreferredAppMode::ForceDark`.
const FORCE_DARK: i32 = 2;
/// `PreferredAppMode::ForceLight`.
const FORCE_LIGHT: i32 = 3;

/// The undocumented `uxtheme.dll` functions that theme popup menus; Windows has no public API for that, and every
/// app with dark native menus (Explorer, Notepad++, Chromium) uses these.
struct MenuTheme {
    /// Sets the mode.
    set_mode: SetPreferredAppMode,
    /// Applies it.
    flush: FlushMenuThemes,
}

impl MenuTheme {
    /// Finds the functions; `None` if `uxtheme.dll` lacks them (logged).
    fn load() -> Option<Self> {
        // SAFETY: loads a system library by name (kept loaded for the life of the process); the ordinals are
        // passed as `MAKEINTRESOURCEA` values, as `GetProcAddress` expects.
        let (set_mode, flush) = unsafe {
            let module = LoadLibraryW(w!("uxtheme.dll")).inspect_err(|error| log::warn!("uxtheme: {error}")).ok()?;
            (GetProcAddress(module, PCSTR(135 as *const u8)), GetProcAddress(module, PCSTR(136 as *const u8)))
        };
        let (Some(set_mode), Some(flush)) = (set_mode, flush) else {
            log::warn!("uxtheme has no menu theme functions");
            return None;
        };
        // SAFETY: ordinals 135 and 136 of uxtheme.dll are `SetPreferredAppMode(int) -> int` and
        // `FlushMenuThemes()` since Windows 10 1903 (on 1809 ordinal 135 takes a BOOL: any mode allows dark).
        unsafe {
            Some(Self {
                set_mode: std::mem::transmute::<unsafe extern "system" fn() -> isize, SetPreferredAppMode>(set_mode),
                flush: std::mem::transmute::<unsafe extern "system" fn() -> isize, FlushMenuThemes>(flush),
            })
        }
    }

    /// Makes the process's popup menus dark or light.
    fn set(&self, dark: bool) {
        // SAFETY: the pointers have these signatures (`load`); both only change process-wide theme state.
        unsafe {
            (self.set_mode)(if dark { FORCE_DARK } else { FORCE_LIGHT });
            (self.flush)();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_start_option_is_taken_out() {
        let mut args = vec!["--tray".to_owned(), "1.1.1.1".to_owned()];
        assert!(take_start_option(&mut args));
        assert_eq!(args, ["1.1.1.1"]);
        assert!(!take_start_option(&mut args), "only once");
        assert_eq!(args, ["1.1.1.1"]);
    }
}
