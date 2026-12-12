//! The Win32 shell: a main window holding the drive list, a hand-drawn
//! toolbar and breadcrumb row, the map, and a hand-drawn status row.
//!
//! Everything drawn here takes its colours from the active
//! [`Palette`] — light, dark, or as Windows apps are set — so one switch
//! repaints the window; the title bar and the drive list follow through
//! their own dark themes. Menus and task dialogs stay light: Windows has no
//! documented way to darken them.
//!
//! All behavior lives in [`Session`]; this module turns input into session
//! calls and draws what the session says. The map is painted once per
//! layout into a cached bitmap — tiles from the library's pixel buffer in
//! one copy, then captions with GDI text — so moving the mouse costs one
//! bitmap copy plus the highlight and tooltip.
//!
//! Re-entrancy: dialogs, menus, and the shell's "open" run their own message
//! loops, which paint and fire timers while they are up. No `RefCell` borrow
//! is held across such a call, and painting uses `try_borrow`, so a nested
//! message never finds state borrowed and never panics.

mod gdi;
mod pages;
mod toolbar;

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
use std::time::{Duration, Instant};

use topos::format::{self, exact_bytes, pretty_bytes};
use topos::scanner;
use topos::session::{
    Activity, DeleteRequest, MountProbeResult, Session, Settings, WheelHintAnchor, WheelZoomTarget,
};
use topos::theme::{Appearance, Palette};
use topos::treemap::{self, Density, Direction, NO_PARENT, TileKind};
use topos::view::{self, FileType, Rgb, View};
use winsafe::{self as w, co, guard::DeleteObjectGuard, gui, prelude::*};

use gdi::Fonts;
use toolbar::{Pointer, Slot, Tool};

/// Polls background work while a scan, delete, or cache read runs.
const POLL_TIMER: usize = 1;
const POLL_MS: u32 = 33;
/// Shows the hover tooltip once the pointer rests on a tile.
const TIP_TIMER: usize = 2;
const TIP_DELAY_MS: u32 = 400;
/// Refreshes the current drive's free space while the window is visible, so
/// space cleared in another window shows up without a manual reload.
const DRIVES_TIMER: usize = 3;
const DRIVES_POLL_MS: u32 = 3_000;
/// Collects results from an in-flight drive refresh when no scan or delete is
/// running: checks once quickly, then backs off if a volume is slow.
const DRIVE_RESULT_TIMER: usize = 4;
const DRIVE_RESULT_FAST_MS: u32 = 50;
const DRIVE_RESULT_SLOW_MS: u32 = 500;
/// Clears an expired unselected wheel anchor so the status hint updates as
/// soon as the anchor stops locking scroll-up.
const WHEEL_ANCHOR_TIMER: usize = 5;
/// Maximum time the drive menu waits for a fresh drive snapshot before
/// opening with the last known values (never stalls on a slow volume).
const DRIVE_MENU_WAIT: Duration = Duration::from_millis(100);

/// The window's icon group in the exe (`build.rs`): Windows halves its large
/// frame for the title bar, and this group's large frames are the small
/// drawings doubled, so the halving is exact.
const WINDOW_ICON_ID: u16 = 2;

// Menu command identifiers.
const CMD_OPEN: u16 = 101;
const CMD_REVEAL: u16 = 102;
const CMD_ZOOM_IN: u16 = 103;
const CMD_ZOOM_OUT: u16 = 104;
const CMD_DELETE: u16 = 105;
const CMD_CLEAR_SELECT: u16 = 106;
const SET_FREE_SPACE: u16 = 201;
const SET_CONFIRM: u16 = 202;
const SET_BY_TYPE: u16 = 203;
const SET_CLASSIC_FONT: u16 = 204;
const SET_APPEARANCE_SYSTEM: u16 = 211;
const SET_APPEARANCE_LIGHT: u16 = 212;
const SET_APPEARANCE_DARK: u16 = 213;
const SET_DENSITY_DETAILED: u16 = 221;
const SET_DENSITY_BALANCED: u16 = 222;
const SET_DENSITY_SIMPLE: u16 = 223;
/// Drive menu items are this plus the item's index.
const CMD_DRIVE: u16 = 301;
// Keyboard accelerators (Alt+Left, Alt+Right, Alt+Up), as in Explorer.
const ACC_BACK: u16 = 401;
const ACC_FORWARD: u16 = 402;
const ACC_UP: u16 = 403;
const ACC_HELP: u16 = 404;
const CMD_HELP: u16 = 501;
const CMD_ABOUT: u16 = 502;
/// One notch of a mouse wheel.
const WHEEL_NOTCH: i32 = 120;
/// Pause after which buffered touchpad pinch deltas and continuous wheel/touch
/// hover-gesture anchors reset so a new gesture starts fresh.
const WHEEL_GESTURE_IDLE: Duration = Duration::from_millis(400);
/// Shorter anchor pause for full-notch unmodified `WM_MOUSEWHEEL` streams: long
/// enough to hold a touchpad's consecutive `+120` swipe packets on the initial
/// folder, short enough that deliberate separate wheel clicks feel responsive.
const WHEEL_BURST_IDLE: Duration = Duration::from_millis(250);
const BUTTON_MOVE: u16 = 1001;

/// Open the window, scanning `start` (or the first drive), and run until it
/// closes.
pub fn run(start: Option<PathBuf>) -> ExitCode {
    // COM for the taskbar button's progress, for the life of the process
    // (the guard is kept, never dropped, so COM is never shut down under
    // the window).
    if let Ok(com) = w::CoInitializeEx(co::COINIT::APARTMENTTHREADED | co::COINIT::DISABLE_OLE1DDE)
    {
        std::mem::forget(com);
    }
    let outcome = App::new(start).and_then(|app| app.wnd.run_main(None));
    match outcome {
        Ok(_) => ExitCode::SUCCESS,
        Err(err) => {
            let _ = w::HWND::NULL.MessageBox(&err.to_string(), "Topos", co::MB::ICONERROR);
            ExitCode::FAILURE
        }
    }
}

/// The painted map for one layout.
struct MapCache {
    view: View,
    /// Tiles and captions, ready to copy to the screen.
    bitmap: DeleteObjectGuard<w::HBITMAP>,
    classic_font: bool,
    /// Total capacity of the drive shown in the free-space tile, when shown.
    free_total: Option<u64>,
}

/// Where a click in the breadcrumb row goes.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Crumb {
    Back,
    Forward,
    /// The whole drive or folder that was scanned.
    Home,
    /// Zoom to this folder.
    Zoom(Vec<usize>),
}

/// Text last pushed to native controls, so unchanged text is not resent.
#[derive(Default)]
struct Shown {
    title: String,
    status: [String; 2],
    drives: Vec<String>,
    drive_index: Option<u32>,
}

enum MapHit {
    Hit(Vec<usize>),
    Miss,
    Stale,
    Unavailable,
}

#[derive(Clone, Copy)]
enum WheelTick {
    /// Exact `MSG.time` captured from the message queue before dispatch.
    Queued(u32),
    /// Dispatch-time tick (`GetTickCount64() as u32`) when no queued wheel
    /// message was peeked ahead of dispatch.
    Dispatched(u32),
}

/// Wheel and touchpad-gesture tracking state kept on [`Ui`].
#[derive(Default)]
struct WheelGesture {
    /// Wheel movement not yet a whole notch (touchpads send small steps).
    delta: i32,
    /// Scan generation that produced any non-zero fractional remainder in
    /// `delta`, so a rescan never combines old fractional steps with a new tree.
    remainder_generation: Option<u64>,
    /// When the last wheel/touch-gesture message finished handling.
    at: Option<Instant>,
    /// Timestamp of the last wheel/touch-gesture message, distinguishing exact
    /// queued `MSG.time` from fallback dispatch time so backwards jumps after
    /// an unexpected stall never falsely merge separate gestures.
    tick: Option<WheelTick>,
    /// Next queued wheel message peeked before returning to the message loop
    /// (`(message, wParam, lParam, time)`) so its exact `MSG.time` is known
    /// when dispatched.
    peeked: Option<(co::WM, usize, isize, u32)>,
    /// System tick (`GetTickCount64() as u32`) when the queue was last observed
    /// empty of wheel messages, bounding `T2 - T1` if a first packet fell back
    /// to dispatch time.
    queue_empty_tick: Option<u32>,
    /// Scan generation when the active wheel/touch gesture began, so a rescan
    /// landing mid-gesture never retargets or restarts the rest of the gesture.
    generation: Option<u64>,
    /// Screen coordinates where the active wheel/touch gesture began, so
    /// pointer movement anywhere (on-map or off-map) starts a fresh gesture.
    pos: Option<(i32, i32)>,
    /// Whether the active wheel stream has been continuous (pointer wheel,
    /// pinch, or sub-notch high-res steps) since the last idle boundary.
    continuous: bool,
    /// Whether the active wheel stream is a `MK_CONTROL` pinch-to-zoom stream.
    pinch: bool,
    /// Folder anchored at the start of an unselected wheel/pinch gesture,
    /// preventing re-layout inertia from drifting into unrelated tiles.
    target: Option<Vec<usize>>,
}

impl WheelGesture {
    /// Clear all wheel and gesture state (leaving `queue_empty_tick` intact).
    fn reset(&mut self) {
        let queue_empty_tick = self.queue_empty_tick;
        *self = Self {
            queue_empty_tick,
            ..Self::default()
        };
    }

    fn clear_remainder(&mut self) {
        self.delta = 0;
        self.remainder_generation = None;
    }

    /// End the active gesture when the pointer moves or leaves a control,
    /// clearing any partial pinch remainder while preserving unmodified
    /// high-resolution wheel remainder. Returns whether state was cleared.
    fn end_gesture(&mut self) -> bool {
        if self.target.is_none() && self.generation.is_none() && !self.pinch {
            return false;
        }
        self.target = None;
        self.generation = None;
        self.pos = None;
        self.at = None;
        self.tick = None;
        if self.pinch {
            self.clear_remainder();
            self.pinch = false;
        }
        true
    }

    /// Check whether the idle window has elapsed on `WHEEL_ANCHOR_TIMER`.
    /// Returns `Some(remaining_ms)` to re-arm the timer if early, or `None`
    /// once expired (clearing gesture state and any fractional pinch delta).
    fn expire_on_timer(&mut self) -> Option<u32> {
        let at = self.at?;
        let idle = self.anchor_idle();
        if let Some(left) = idle.checked_sub(at.elapsed())
            && !left.is_zero()
        {
            return Some(u32::try_from(left.as_millis()).unwrap_or(1).max(16));
        }
        self.at = None;
        self.tick = None;
        self.target = None;
        self.generation = None;
        self.pos = None;
        if self.pinch {
            self.clear_remainder();
        }
        None
    }

    fn anchor_idle(&self) -> Duration {
        if self.continuous {
            WHEEL_GESTURE_IDLE
        } else {
            WHEEL_BURST_IDLE
        }
    }

    fn gesture_active(&self) -> bool {
        self.at.is_some_and(|at| at.elapsed() <= self.anchor_idle())
    }

    fn active_anchor(&self, generation: u64) -> WheelHintAnchor<'_> {
        if !self.gesture_active() {
            return WheelHintAnchor::None;
        }
        // If a rescan finished mid-gesture (whether the gesture started
        // selected or unselected), keep the in-flight gesture stopped until
        // it ends or the pointer moves.
        if self
            .generation
            .is_some_and(|gesture_gen| gesture_gen != generation)
        {
            return WheelHintAnchor::Stopped;
        }
        match self.target.as_deref() {
            Some(folder) => WheelHintAnchor::Folder(folder),
            None => WheelHintAnchor::None,
        }
    }
}

/// Window-side state: fonts, the painted map, and pointer tracking.
struct Ui {
    dpi: u32,
    fonts: Fonts,
    /// Caption line heights for the two map fonts, in pixels.
    line_classic: u32,
    line_modern: u32,
    cache: Option<MapCache>,
    /// Reused for map paints; replaced on resize and released on minimise.
    map_back_buffer: Option<gdi::BackBuffer>,
    /// Last pointer position over the map.
    mouse: Option<(i32, i32)>,
    /// Tile under the pointer.
    hover: Option<usize>,
    /// Where the tooltip is shown, once the pointer has rested.
    tip: Option<(i32, i32)>,
    map_tracking: bool,
    slots: Vec<Slot>,
    pointer: Pointer,
    tools_tracking: bool,
    /// Breadcrumb links (and the Back and Forward arrows) and where each
    /// one goes.
    crumbs: Vec<(w::RECT, Crumb)>,
    /// The folder tile a double-click under the pointer would open, outlined
    /// while the pointer rests on the map, and the status line saying so.
    target: Option<usize>,
    hint: Option<String>,
    wheel: WheelGesture,
    crumb_hover: Option<usize>,
    /// The breadcrumb button held down, drawn pressed.
    crumb_pressed: Option<usize>,
    crumbs_tracking: bool,
    drives_hover: bool,
    drives_tracking: bool,
    status_tracking: bool,
    wnd_tracking: bool,
    polling: bool,
    drive_result_poll: Option<u32>,
    drives_polling: bool,
    shown: Shown,
    /// The colours everything is drawn with right now.
    palette: &'static Palette,
    /// When the running background work began, for the sweeping bars.
    busy_since: Option<Instant>,
    /// The taskbar button, for showing progress on it, and what it shows.
    taskbar: Option<w::ITaskbarList3>,
    taskbar_shown: Option<(co::TBPF, u64)>,
}

impl Ui {
    fn new(dpi: u32) -> w::AnyResult<Self> {
        let fonts = Fonts::new(dpi)?;
        let screen = w::HWND::NULL.GetDC()?;
        let line = |font: &w::HFONT| -> w::AnyResult<u32> {
            let _old = screen.SelectObject(font)?;
            let metrics = screen.GetTextMetrics()?;
            Ok(u32::try_from(metrics.tmHeight.max(1)).unwrap_or(13) + 1)
        };
        let line_classic = line(&fonts.map_classic)?;
        let line_modern = line(&fonts.map_modern)?;
        Ok(Self {
            dpi,
            fonts,
            line_classic,
            line_modern,
            cache: None,
            map_back_buffer: None,
            mouse: None,
            hover: None,
            tip: None,
            map_tracking: false,
            slots: Vec::new(),
            pointer: Pointer::default(),
            tools_tracking: false,
            crumbs: Vec::new(),
            target: None,
            hint: None,
            wheel: WheelGesture::default(),
            crumb_hover: None,
            crumb_pressed: None,
            crumbs_tracking: false,
            drives_hover: false,
            drives_tracking: false,
            status_tracking: false,
            wnd_tracking: false,
            polling: false,
            drive_result_poll: None,
            drives_polling: false,
            shown: Shown::default(),
            palette: Palette::of(false),
            busy_since: None,
            taskbar: None,
            taskbar_shown: None,
        })
    }

    fn px(&self, value: i32) -> i32 {
        gdi::mul_div(value, self.dpi, 96)
    }

    fn scale(&self) -> f32 {
        self.dpi as f32 / 96.0
    }

    fn active_wheel_anchor(&self, generation: u64) -> WheelHintAnchor<'_> {
        self.wheel.active_anchor(generation)
    }
}

#[derive(Clone)]
struct App {
    wnd: gui::WindowMain,
    map: gui::WindowControl,
    /// The drive field: shows the drive or folder on the map and opens
    /// the drive menu. Drawn by hand, so it follows the palette (a native
    /// combo box cannot be made dark without undocumented calls).
    drives: gui::WindowControl,
    tools: gui::WindowControl,
    crumbs: gui::WindowControl,
    status: gui::WindowControl,
    session: Rc<RefCell<Session>>,
    /// `%LOCALAPPDATA%\Topos`: settings and each drive's last scan.
    data_dir: Option<PathBuf>,
    settings_file: Option<PathBuf>,
    ui: Rc<RefCell<Ui>>,
}

impl App {
    fn new(start: Option<PathBuf>) -> w::AnyResult<Self> {
        let dpi = u32::try_from(gui::dpi_x(96)).unwrap_or(96);
        let ui = Ui::new(dpi)?;
        let wnd = gui::WindowMain::new(gui::WindowMainOpts {
            title: "Topos",
            class_icon: gui::Icon::Id(WINDOW_ICON_ID),
            size: gui::dpi(1280, 800),
            style: co::WS::OVERLAPPEDWINDOW | co::WS::CLIPCHILDREN | co::WS::VISIBLE,
            // The map handles its own keys; dialog navigation would take
            // Enter and Escape from it.
            process_dlg_msgs: false,
            accel_table: accelerators(),
            ..Default::default()
        });
        let custom = || gui::WindowControlOpts {
            class_bg_brush: gui::Brush::None,
            size: (1, 1),
            style: co::WS::CHILD | co::WS::VISIBLE | co::WS::CLIPSIBLINGS,
            ..Default::default()
        };
        // Created first, so it is the child that takes the focus.
        let map = gui::WindowControl::new(
            &wnd,
            gui::WindowControlOpts {
                style: co::WS::CHILD | co::WS::VISIBLE | co::WS::TABSTOP | co::WS::CLIPSIBLINGS,
                ..custom()
            },
        );
        let drives = gui::WindowControl::new(&wnd, custom());
        let tools = gui::WindowControl::new(&wnd, custom());
        let crumbs = gui::WindowControl::new(&wnd, custom());
        let status = gui::WindowControl::new(&wnd, custom());
        // Setup choices and each drive's last scan share the app folder.
        let data_dir = std::env::var_os("LOCALAPPDATA")
            .filter(|dir| !dir.is_empty())
            .map(|dir| PathBuf::from(dir).join("Topos"));
        let settings_file = data_dir.as_ref().map(|dir| dir.join("settings.txt"));
        let settings = settings_file
            .as_deref()
            .and_then(|path| Settings::load(path).ok())
            .unwrap_or_default();
        let mut session = Session::new_paused(start, scanner::drives(), data_dir.clone());
        session.set_mount_probe(probe_mount_space);
        session.set_mount_discover(discover_mounts);
        session.set_supplemental_mounts(scanner::drive_mounts);
        session.set_volume_identity(resolve_volume_identity);
        session.start_initial_scan();
        session.refresh_target_drive_space();
        session.settings = settings;
        session.system_dark = system_wants_dark();
        let app = Self {
            wnd,
            map,
            drives,
            tools,
            crumbs,
            status,
            session: Rc::new(RefCell::new(session)),
            data_dir,
            settings_file,
            ui: Rc::new(RefCell::new(ui)),
        };
        app.main_events();
        app.map_events();
        app.tools_events();
        app.crumbs_events();
        app.status_events();
        app.drives_events();
        Ok(app)
    }

    // ---- main window -------------------------------------------------

    fn main_events(&self) {
        let app = self.clone();
        self.wnd.on().wm_create(move |_| {
            app.connect_taskbar();
            app.apply_theme();
            app.layout();
            app.ensure_polling();
            app.sync_drives_timer(false);
            app.refresh();
            let _ = app.map.hwnd().SetFocus();
            Ok(0)
        });
        let app = self.clone();
        self.wnd.on().wm_size(move |_| {
            if app.wnd.hwnd().IsIconic()
                && let Ok(mut ui) = app.ui.try_borrow_mut()
            {
                ui.map_back_buffer = None;
            }
            app.sync_drives_timer(true);
            app.layout();
            Ok(())
        });
        let app = self.clone();
        self.wnd.on().wm_get_min_max_info(move |p| {
            if let Ok(ui) = app.ui.try_borrow() {
                p.info.ptMinTrackSize = w::POINT::with(ui.px(640), ui.px(420));
            }
            Ok(())
        });
        let app = self.clone();
        self.wnd.on().wm_command_acc_menu(ACC_HELP, move || {
            app.show_page(pages::Kind::Help);
            Ok(())
        });
        for (id, action) in [
            (ACC_BACK, Nav::Back),
            (ACC_FORWARD, Nav::Forward),
            (ACC_UP, Nav::Up),
        ] {
            let app = self.clone();
            self.wnd.on().wm_command_acc_menu(id, move || {
                app.navigate(action);
                Ok(())
            });
        }
        // Sign-out, shutdown, and Setup closing Topos to update it (Restart
        // Manager): close as the window's own close button would. Nothing
        // must finish first: settings are saved as they change, and a scan's
        // cache file is written whole or not at all.
        let app = self.clone();
        self.wnd.on().wm(co::WM::ENDSESSION, move |p| {
            if p.wparam != 0 {
                app.wnd.close();
            }
            Ok(0)
        });
        let app = self.clone();
        self.wnd.on().wm_timer(POLL_TIMER, move || {
            app.poll_session(false);
            Ok(())
        });
        let app = self.clone();
        self.wnd.on().wm_timer(DRIVE_RESULT_TIMER, move || {
            app.poll_session(true);
            Ok(())
        });
        let app = self.clone();
        self.wnd.on().wm_timer(DRIVES_TIMER, move || {
            app.poll_target_drive_space();
            Ok(())
        });
        // Returning from Explorer, Disk Cleanup, or emptying the Recycle Bin:
        // refresh all mounted drives' free space off the UI thread.
        let app = self.clone();
        self.wnd.on().wm_activate_app(move |p| {
            if p.is_being_activated {
                app.refresh_drives();
            }
            Ok(())
        });
        // A drive mounted or removed while Topos is open.
        let app = self.clone();
        self.wnd.on().wm_device_change(move |p| {
            let volume_event = matches!(
                p.event,
                co::DBT::DEVICEARRIVAL | co::DBT::DEVICEREMOVECOMPLETE
            ) && p
                .data
                .is_none_or(|hdr| hdr.dbch_devicetype == co::DBT_DEVTYP::VOLUME);
            if volume_event {
                app.refresh_drives();
            }
            Ok(())
        });
        // Keys belong to the map, whichever child winsafe hands the main
        // window's focus to.
        let app = self.clone();
        self.wnd.on().wm_set_focus(move |_| {
            let _ = app.map.hwnd().SetFocus();
            Ok(())
        });
        let app = self.clone();
        self.wnd.on().wm_mouse_move(move |p| {
            if let Ok(mut ui) = app.ui.try_borrow_mut()
                && !ui.wnd_tracking
                && let Some(hwnd) = app.wnd.hwnd().GetAncestor(co::GA::ROOT)
            {
                ui.wnd_tracking = track_leave_hwnd(hwnd);
            }
            app.note_pointer_move(app.wnd.hwnd(), p.coords);
            Ok(())
        });
        let app = self.clone();
        self.wnd.on().wm_mouse_leave(move || {
            if let Ok(mut ui) = app.ui.try_borrow_mut() {
                ui.wnd_tracking = false;
            }
            app.note_pointer_leave();
            Ok(())
        });
        // Forward wheel and Precision Touchpad zoom gestures that bubble to
        // the top-level window (e.g. when the pointer rests over the toolbar
        // or breadcrumbs while an item is selected on the map).
        let app = self.clone();
        self.wnd.on().wm(co::WM::MOUSEWHEEL, move |p| {
            app.handle_mouse_wheel(p.wparam, p.lparam);
            Ok(0)
        });
        let app = self.clone();
        self.wnd.on().wm(co::WM::POINTERWHEEL, move |p| {
            app.handle_pointer_wheel(p.wparam, p.lparam);
            Ok(0)
        });
        // Windows announces a change of the app light/dark mode (among many
        // other settings) to every top-level window; re-read it each time.
        let app = self.clone();
        self.wnd.on().wm(co::WM::WININICHANGE, move |_| {
            let dark = system_wants_dark();
            let changed = app.session.try_borrow_mut().is_ok_and(|mut session| {
                let changed = session.system_dark != dark;
                session.system_dark = dark;
                changed
            });
            if changed {
                app.apply_theme();
            }
            Ok(0)
        });
    }

    /// Place the child windows for the current client size.
    fn layout(&self) {
        let Ok(client) = self.wnd.hwnd().GetClientRect() else {
            return;
        };
        let (bar, row, gap, combo_x, combo_w) = match self.ui.try_borrow() {
            // The breadcrumb row is tall enough for its Back, Forward, and
            // Home buttons to be easy targets.
            Ok(ui) => (ui.px(34), ui.px(30), ui.px(8), ui.px(6), ui.px(220)),
            Err(_) => return,
        };
        let status_h = match self.ui.try_borrow() {
            Ok(ui) => ui.px(23),
            Err(_) => return,
        };
        let place = |hwnd: &w::HWND, x: i32, y: i32, cx: i32, cy: i32| {
            let _ = hwnd.SetWindowPos(
                w::HwndPlace::None,
                w::POINT::with(x, y),
                w::SIZE::with(cx.max(0), cy.max(0)),
                co::SWP::NOZORDER | co::SWP::NOACTIVATE,
            );
        };
        // The drive control fills the toolbar row's left end, so no part of
        // the main window's own background shows; its field sits inside.
        let tools_x = combo_x + combo_w + gap;
        place(self.drives.hwnd(), 0, 0, tools_x, bar);
        place(self.tools.hwnd(), tools_x, 0, client.right - tools_x, bar);
        place(self.crumbs.hwnd(), 0, bar, client.right, row);
        place(
            self.map.hwnd(),
            0,
            bar + row,
            client.right,
            client.bottom - bar - row - status_h,
        );
        place(
            self.status.hwnd(),
            0,
            client.bottom - status_h,
            client.right,
            status_h,
        );
        self.peek_next_wheel();
    }

    /// Resolve the palette from the Appearance choice and Windows' mode, and
    /// repaint everything with it: the title bar and every drawn row. The map rebuilds itself, since its key holds
    /// the darkness.
    fn apply_theme(&self) {
        let Ok(dark) = self.session.try_borrow().map(|session| session.dark()) else {
            return;
        };
        if let Ok(mut ui) = self.ui.try_borrow_mut() {
            ui.palette = Palette::of(dark);
        }
        let _ = self
            .wnd
            .hwnd()
            .DwmSetWindowAttribute(w::DwmAttr::UseImmersiveDarkMode(dark));
        let _ = self.wnd.hwnd().InvalidateRect(None, true);
        for hwnd in [
            self.drives.hwnd(),
            self.tools.hwnd(),
            self.crumbs.hwnd(),
            self.map.hwnd(),
            self.status.hwnd(),
        ] {
            let _ = hwnd.InvalidateRect(None, true);
        }
    }

    /// The taskbar button's progress, when the shell offers it.
    fn connect_taskbar(&self) {
        let taskbar = w::CoCreateInstance::<w::ITaskbarList3>(
            &co::CLSID::TaskbarList,
            None::<&w::IUnknown>,
            co::CLSCTX::INPROC_SERVER,
        )
        .ok()
        .filter(|taskbar| taskbar.HrInit().is_ok());
        if let Ok(mut ui) = self.ui.try_borrow_mut() {
            ui.taskbar = taskbar;
        }
    }

    /// Keep the progress shown in step with the work: note when it began
    /// (for the sweeping bars), and set the taskbar button's bar, which
    /// shows even while Topos is minimised. The button is told only of
    /// changes; a call that fails (the button may not exist yet) is retried
    /// on the next poll.
    fn update_progress(&self, activity: Option<Activity>) {
        let Ok(mut ui) = self.ui.try_borrow_mut() else {
            return;
        };
        match (activity.is_some(), ui.busy_since.is_some()) {
            (true, false) => ui.busy_since = Some(Instant::now()),
            (false, true) => ui.busy_since = None,
            _ => {}
        }
        let wanted = match activity {
            None => (co::TBPF::NOPROGRESS, 0),
            // In 0..=990 by the share's cap.
            Some(Activity::Scanning { done: Some(done) }) => {
                (co::TBPF::NORMAL, (done * 1000.0) as u64)
            }
            Some(_) => (co::TBPF::INDETERMINATE, 0),
        };
        if ui.taskbar_shown == Some(wanted) {
            return;
        }
        let Some(taskbar) = &ui.taskbar else {
            return;
        };
        let hwnd = self.wnd.hwnd();
        let shown = if wanted.0 == co::TBPF::NORMAL {
            taskbar.SetProgressValue(hwnd, wanted.1, 1000).is_ok()
        } else {
            taskbar.SetProgressState(hwnd, wanted.0).is_ok()
        };
        if shown {
            ui.taskbar_shown = Some(wanted);
        }
    }

    /// Keep polling while background work runs: scan/delete/cache work uses
    /// the 33 ms animation timer, while drive-only refreshes use a lightweight
    /// timer that backs off on slow volumes and pauses when minimised.
    fn ensure_polling(&self) {
        let (fast_work, drives_work) =
            self.session.try_borrow().map_or((false, false), |session| {
                (session.has_fast_work(), session.is_refreshing_drives())
            });
        let Ok(mut ui) = self.ui.try_borrow_mut() else {
            return;
        };
        if fast_work {
            if !ui.polling {
                ui.polling = self.wnd.hwnd().SetTimer(POLL_TIMER, POLL_MS, None).is_ok();
            }
            if ui.drive_result_poll.is_some() {
                let _ = self.wnd.hwnd().KillTimer(DRIVE_RESULT_TIMER);
                ui.drive_result_poll = None;
            }
            return;
        }
        if ui.polling {
            let _ = self.wnd.hwnd().KillTimer(POLL_TIMER);
            ui.polling = false;
        }
        if drives_work && !self.wnd.hwnd().IsIconic() {
            if ui.drive_result_poll.is_none()
                && self
                    .wnd
                    .hwnd()
                    .SetTimer(DRIVE_RESULT_TIMER, DRIVE_RESULT_FAST_MS, None)
                    .is_ok()
            {
                ui.drive_result_poll = Some(DRIVE_RESULT_FAST_MS);
            }
        } else if ui.drive_result_poll.is_some() {
            let _ = self.wnd.hwnd().KillTimer(DRIVE_RESULT_TIMER);
            ui.drive_result_poll = None;
        }
    }

    /// Pause the periodic drive-space timer (and any drive-only result timer)
    /// while minimised so Topos wakes nothing in the background, and resume
    /// them (optionally triggering a full refresh) when restored.
    fn sync_drives_timer(&self, refresh_on_restore: bool) {
        let iconic = self.wnd.hwnd().IsIconic();
        let mut restored = false;
        if let Ok(mut ui) = self.ui.try_borrow_mut() {
            if iconic {
                if ui.drives_polling {
                    let _ = self.wnd.hwnd().KillTimer(DRIVES_TIMER);
                    ui.drives_polling = false;
                }
                if ui.drive_result_poll.is_some() {
                    let _ = self.wnd.hwnd().KillTimer(DRIVE_RESULT_TIMER);
                    ui.drive_result_poll = None;
                }
            } else if !ui.drives_polling {
                ui.drives_polling = self
                    .wnd
                    .hwnd()
                    .SetTimer(DRIVES_TIMER, DRIVES_POLL_MS, None)
                    .is_ok();
                restored = refresh_on_restore;
            }
        }
        if restored {
            self.refresh_drives();
        } else if !iconic {
            self.ensure_polling();
        }
    }

    /// Request a full drive-list and free-space refresh off the UI thread.
    fn refresh_drives(&self) {
        let changed = self
            .session
            .try_borrow_mut()
            .is_ok_and(|mut session| session.refresh_drives());
        self.ensure_polling();
        if changed {
            self.refresh();
        }
    }

    /// Lightweight periodic check of the active target drive's free space
    /// only (does not touch other volumes or run during an active scan).
    fn poll_target_drive_space(&self) {
        if self.wnd.hwnd().IsIconic() {
            return;
        }
        let started = self.session.try_borrow_mut().is_ok_and(|mut session| {
            if session.is_scanning() {
                return false;
            }
            session.refresh_target_drive_space();
            session.is_refreshing_drives()
        });
        if started
            && let Ok(mut ui) = self.ui.try_borrow_mut()
            && !ui.polling
            && ui.drive_result_poll == Some(DRIVE_RESULT_SLOW_MS)
            && self
                .wnd
                .hwnd()
                .SetTimer(DRIVE_RESULT_TIMER, DRIVE_RESULT_FAST_MS, None)
                .is_ok()
        {
            ui.drive_result_poll = Some(DRIVE_RESULT_FAST_MS);
        }
        self.ensure_polling();
    }

    fn poll_session(&self, from_drive_timer: bool) {
        let Ok(mut session) = self.session.try_borrow_mut() else {
            return;
        };
        let was_scanning = session.is_scanning();
        let was_deleting = session.is_deleting();
        let mut changed = session.poll();
        if ((was_scanning && !session.is_scanning()) || (was_deleting && !session.is_deleting()))
            && session.refresh_drives()
        {
            changed = true;
        }
        let scan_ended = was_scanning && !session.is_scanning();
        let fast_work = session.has_fast_work();
        let drives_work = session.is_refreshing_drives();
        let animating = session.activity().is_some();
        drop(session);

        if from_drive_timer
            && !fast_work
            && drives_work
            && !self.wnd.hwnd().IsIconic()
            && let Ok(mut ui) = self.ui.try_borrow_mut()
            && ui.drive_result_poll == Some(DRIVE_RESULT_FAST_MS)
            && self
                .wnd
                .hwnd()
                .SetTimer(DRIVE_RESULT_TIMER, DRIVE_RESULT_SLOW_MS, None)
                .is_ok()
        {
            ui.drive_result_poll = Some(DRIVE_RESULT_SLOW_MS);
        }
        self.ensure_polling();

        let needs_refresh = changed
            || animating
            || (!from_drive_timer && self.ui.try_borrow().is_ok_and(|ui| ui.busy_since.is_some()));
        if needs_refresh {
            self.refresh_after_poll(changed);
        }
        if scan_ended {
            self.refresh_hover_hint();
        }
        if changed {
            self.peek_next_wheel();
        }
    }

    /// Bring the title, status bar, drive list, and drawn rows up to date
    /// with the session.
    fn refresh(&self) {
        self.refresh_after_poll(true);
    }

    /// Polling keeps progress animated, but a map already on screen needs
    /// no paint until the session changes. Commands request a full refresh.
    fn refresh_after_poll(&self, changed: bool) {
        let was_busy = self.ui.try_borrow().is_ok_and(|ui| ui.busy_since.is_some());
        let (title, status, drives, drive_index, animating) = {
            let Ok(session) = self.session.try_borrow() else {
                return;
            };
            let activity = session.activity();
            self.update_progress(activity);
            let status = [
                session
                    .progress_line()
                    .unwrap_or_else(|| session.status().to_owned()),
                session.totals_line().unwrap_or_default(),
            ];
            let (drives, drive_index) = drive_items(&session);
            (
                session.title(),
                status,
                drives,
                drive_index,
                activity.is_some(),
            )
        };
        let Ok(mut ui) = self.ui.try_borrow_mut() else {
            return;
        };
        let shown = &mut ui.shown;
        let new_title = (shown.title != title).then(|| title.clone());
        let new_status = (shown.status != status).then(|| status.clone());
        let new_drives = (shown.drives != drives).then(|| drives.clone());
        let new_index = new_drives.is_some() || shown.drive_index != drive_index;
        shown.title = title;
        shown.status = status;
        shown.drives = drives;
        shown.drive_index = drive_index;
        // Before the first map (or after a failed bitmap allocation), keep
        // painting the progress line and retrying map creation.
        let repaint_map = changed || ui.cache.is_none();
        drop(ui);

        // These send messages to other windows; nothing is borrowed now.
        if let Some(title) = new_title {
            let _ = self.wnd.hwnd().SetWindowText(&title);
        }
        let status_changed = new_status.is_some();
        if new_drives.is_some() || new_index {
            let _ = self.drives.hwnd().InvalidateRect(None, false);
        }
        if changed || animating || was_busy {
            let _ = self.crumbs.hwnd().InvalidateRect(None, false);
        }
        if changed {
            let _ = self.tools.hwnd().InvalidateRect(None, false);
        }
        if repaint_map {
            let _ = self.map.hwnd().InvalidateRect(None, false);
        }
        if status_changed {
            let _ = self.status.hwnd().InvalidateRect(None, false);
        }
        self.peek_next_wheel();
    }

    /// The drive menu, under the drive field: every drive with its free
    /// space, plus the folder on the map when it is not a drive.
    fn drive_menu(&self) {
        // Refresh all drives before opening the menu, with a short bounded
        // wait so free space is current without ever stalling on a slow disk.
        if let Ok(mut session) = self.session.try_borrow_mut() {
            session.refresh_drives_and_wait(DRIVE_MENU_WAIT);
        }
        self.ensure_polling();
        self.refresh();
        let mounts: Vec<PathBuf> = self.session.try_borrow().map_or_else(
            |_| Vec::new(),
            |session| {
                session
                    .drives()
                    .iter()
                    .map(|drive| PathBuf::from(&drive.mount))
                    .collect()
            },
        );
        let (items, current, below) = {
            let Ok(ui) = self.ui.try_borrow() else {
                return;
            };
            let below = self
                .drives
                .hwnd()
                .GetClientRect()
                .map_or(w::POINT::default(), |rc| {
                    let field = drive_field(rc, &ui);
                    w::POINT::with(field.left, field.bottom)
                });
            (ui.shown.drives.clone(), ui.shown.drive_index, below)
        };
        let entries: Vec<(u16, &str, bool, Option<bool>)> = items
            .iter()
            .enumerate()
            .filter_map(|(index, text)| {
                let id = CMD_DRIVE.checked_add(u16::try_from(index).ok()?)?;
                let current = current.and_then(|c| usize::try_from(c).ok()) == Some(index);
                Some((id, text.as_str(), true, Some(current)))
            })
            .collect();
        let choice = popup(self.drives.hwnd(), below, &entries);
        if let Some(id) = choice.and_then(|id| id.checked_sub(CMD_DRIVE))
            && let Some(root) = mounts.get(usize::from(id))
        {
            self.drive_chosen(root.clone());
        }
        if let Ok(mut ui) = self.ui.try_borrow_mut() {
            ui.drives_hover = false;
        }
        let _ = self.drives.hwnd().InvalidateRect(None, false);
        self.peek_next_wheel();
    }

    fn drive_chosen(&self, root: PathBuf) {
        {
            let Ok(mut session) = self.session.try_borrow_mut() else {
                return;
            };
            // Revalidate that the clicked drive is still mounted in case it
            // was unplugged while the popup menu was open.
            let still_listed = session
                .drives()
                .iter()
                .any(|drive| Path::new(&drive.mount) == root.as_path());
            if still_listed && session.target() != Some(root.as_path()) {
                session.start_scan(root);
            }
        }
        self.reset_wheel();
        self.ensure_polling();
        self.refresh();
        self.refresh_hover_hint();
        let _ = self.map.hwnd().SetFocus();
    }

    // ---- commands ----------------------------------------------------

    fn run_tool(&self, tool: Tool) {
        match tool {
            Tool::Open => self.open_selected(false),
            Tool::Delete => self.delete(),
            Tool::Setup => self.setup_menu(),
            Tool::Help => self.help_menu(),
            _ => {
                let Ok(mut session) = self.session.try_borrow_mut() else {
                    return;
                };
                match tool {
                    Tool::Reload if session.is_scanning() => session.stop_scan(),
                    Tool::Reload => {
                        session.reload();
                        session.refresh_drives();
                    }
                    Tool::ZoomFull => session.zoom_to(Vec::new()),
                    Tool::ZoomIn => session.zoom_in(),
                    Tool::ZoomOut => session.zoom_out(),
                    Tool::FreeSpace => {
                        session.settings.show_free_space = !session.settings.show_free_space;
                    }
                    _ => {}
                }
                drop(session);
                if tool == Tool::FreeSpace {
                    self.save_settings();
                }
            }
        }
        self.reset_wheel();
        self.ensure_polling();
        self.refresh();
        self.refresh_hover_hint();
    }

    /// Back, Forward, or up one level, from the keyboard, the mouse's side
    /// buttons, or the breadcrumb's arrows.
    fn navigate(&self, action: Nav) {
        if let Ok(mut session) = self.session.try_borrow_mut() {
            match action {
                Nav::Back => session.go_back(),
                Nav::Forward => session.go_forward(),
                Nav::Up => session.zoom_out(),
                Nav::Home => session.zoom_to(Vec::new()),
            }
        }
        self.reset_wheel();
        self.refresh();
        self.refresh_hover_hint();
    }

    /// Move the selection to the neighbouring tile with an arrow key; with
    /// nothing selected on the map, start at its biggest tile.
    fn move_selection(&self, direction: Direction) {
        let next = (|| {
            let ui = self.ui.try_borrow().ok()?;
            let tiles = &ui.cache.as_ref()?.view.tiles;
            let session = self.session.try_borrow().ok()?;
            let zoom = session.zoom();
            let current = session
                .selected()
                .filter(|path| path.len() > zoom.len() && path.starts_with(zoom))
                .and_then(|path| treemap::find(tiles, &path[zoom.len()..]));
            let index = match current {
                Some(index) => treemap::neighbour(tiles, index, direction)?,
                None => {
                    tiles
                        .iter()
                        .enumerate()
                        .filter(|(_, tile)| tile.parent == NO_PARENT && tile.kind.is_node())
                        .max_by(|a, b| a.1.rect.area().total_cmp(&b.1.rect.area()))?
                        .0
                }
            };
            let mut path = zoom.to_vec();
            path.extend(treemap::path_of(tiles, index)?);
            Some(path)
        })();
        if let Some(path) = next
            && let Ok(mut session) = self.session.try_borrow_mut()
        {
            session.select(Some(path));
            if let Some(line) = session.selection_line() {
                session.set_status(line);
            }
        }
        self.reset_wheel();
        self.refresh();
        self.refresh_hover_hint();
    }

    /// Open the selection with its associated program (or show it in
    /// Explorer). The shell call can show its own UI, so nothing is
    /// borrowed while it runs.
    fn open_selected(&self, reveal: bool) {
        let path = {
            let session = self.session.borrow();
            session.selected().and_then(|path| session.fs_path(path))
        };
        let status = match path {
            None => String::from("Nothing selected."),
            Some(path) => {
                let outcome = if reveal {
                    opener::reveal(&path)
                } else {
                    opener::open(&path)
                };
                match outcome {
                    Ok(()) if reveal => format!("Showed {} in Explorer.", path.display()),
                    Ok(()) => format!("Opened {}.", path.display()),
                    Err(err) => format!("Could not open {}: {err}", path.display()),
                }
            }
        };
        self.session.borrow_mut().set_status(status);
        self.refresh();
    }

    fn delete(&self) {
        let request = self.session.borrow_mut().delete_request();
        if let DeleteRequest::Confirm {
            node_path,
            fs_path,
            size,
            generation,
        } = request
        {
            let (yes, stop_asking) = self.confirm_delete(&fs_path, size);
            if yes {
                let mut session = self.session.borrow_mut();
                if stop_asking {
                    session.settings.confirm_before_delete = false;
                }
                session.delete_confirmed(&node_path, generation);
                drop(session);
                if stop_asking {
                    self.save_settings();
                }
            }
        }
        self.ensure_polling();
        self.refresh();
    }

    /// Ask before moving `path` to the Recycle Bin: (move, don't ask again).
    fn confirm_delete(&self, path: &Path, size: u64) -> (bool, bool) {
        let content = format!(
            "{}\n{} ({})\n\nYou can restore it from the Recycle Bin until the bin is emptied.",
            path.display(),
            pretty_bytes(size),
            exact_bytes(size)
        );
        let outcome = w::TaskDialogIndirect(&w::TASKDIALOGCONFIG {
            hwnd_parent: Some(self.wnd.hwnd()),
            flags: co::TDF::ALLOW_DIALOG_CANCELLATION | co::TDF::POSITION_RELATIVE_TO_WINDOW,
            common_buttons: co::TDCBF::CANCEL,
            window_title: Some("Delete"),
            main_icon: w::IconIdTd::Td(co::TD_ICON::WARNING),
            main_instruction: Some("Move this to the Recycle Bin?"),
            content: Some(&content),
            buttons: &[(BUTTON_MOVE, "Move to Recycle Bin")],
            default_button_id: BUTTON_MOVE,
            verification_text: Some("Don't ask again"),
            ..Default::default()
        });
        match outcome {
            Ok((button, _, stop_asking)) => (button.raw() == BUTTON_MOVE, stop_asking),
            Err(_) => (false, false),
        }
    }

    fn setup_menu(&self) {
        let settings = self.session.borrow().settings;
        let anchor = {
            let ui = self.ui.borrow();
            ui.slots
                .iter()
                .find(|slot| slot.tool == Tool::Setup)
                .map(|slot| w::POINT::with(slot.rect.left, slot.rect.bottom))
        };
        let Some(anchor) = anchor else {
            return;
        };
        let choice = popup(
            self.tools.hwnd(),
            anchor,
            &[
                (
                    SET_FREE_SPACE,
                    "Show free space on the map",
                    true,
                    Some(settings.show_free_space),
                ),
                (
                    SET_CONFIRM,
                    "Confirm before delete",
                    true,
                    Some(settings.confirm_before_delete),
                ),
                (
                    SET_BY_TYPE,
                    "Colour files by type (video, audio, images, …)",
                    true,
                    Some(settings.color_by_type),
                ),
                (
                    SET_CLASSIC_FONT,
                    "Classic map font (MS Sans Serif)",
                    true,
                    Some(settings.classic_font),
                ),
                (0, "", false, None),
                (
                    SET_DENSITY_DETAILED,
                    "Detailed map: every item down to 8 × 8 pixels",
                    true,
                    Some(settings.density == Density::Detailed),
                ),
                (
                    SET_DENSITY_BALANCED,
                    "Balanced map: small items grouped, every tile named",
                    true,
                    Some(settings.density == Density::Balanced),
                ),
                (
                    SET_DENSITY_SIMPLE,
                    "Simple map: fewer, larger tiles",
                    true,
                    Some(settings.density == Density::Simple),
                ),
                (0, "", false, None),
                (
                    SET_APPEARANCE_SYSTEM,
                    "Light or dark as Windows apps are set",
                    true,
                    Some(settings.appearance == Appearance::System),
                ),
                (
                    SET_APPEARANCE_LIGHT,
                    "Light",
                    true,
                    Some(settings.appearance == Appearance::Light),
                ),
                (
                    SET_APPEARANCE_DARK,
                    "Dark",
                    true,
                    Some(settings.appearance == Appearance::Dark),
                ),
            ],
        );
        if let Some(choice) = choice {
            let mut session = self.session.borrow_mut();
            let s = &mut session.settings;
            match choice {
                SET_FREE_SPACE => s.show_free_space = !s.show_free_space,
                SET_CONFIRM => s.confirm_before_delete = !s.confirm_before_delete,
                SET_BY_TYPE => s.color_by_type = !s.color_by_type,
                SET_CLASSIC_FONT => s.classic_font = !s.classic_font,
                SET_APPEARANCE_SYSTEM => s.appearance = Appearance::System,
                SET_APPEARANCE_LIGHT => s.appearance = Appearance::Light,
                SET_APPEARANCE_DARK => s.appearance = Appearance::Dark,
                SET_DENSITY_DETAILED => s.density = Density::Detailed,
                SET_DENSITY_BALANCED => s.density = Density::Balanced,
                SET_DENSITY_SIMPLE => s.density = Density::Simple,
                _ => return,
            }
            drop(session);
            self.save_settings();
            if matches!(
                choice,
                SET_APPEARANCE_SYSTEM | SET_APPEARANCE_LIGHT | SET_APPEARANCE_DARK
            ) {
                self.apply_theme();
            }
        }
        self.refresh();
    }

    /// Save at each change, including the toolbar and "Don't ask again",
    /// so closing the window during a scan loses no choices.
    fn save_settings(&self) {
        let settings = self.session.borrow().settings;
        let result = match &self.settings_file {
            Some(path) => settings.save(path),
            None => Err(std::io::Error::other(
                "the local app-data folder is unavailable",
            )),
        };
        if let Err(err) = result {
            self.session.borrow_mut().set_status(format!(
                "Could not save Setup choices: {err}. These choices apply to this launch only."
            ));
        }
    }

    /// The Help menu under its toolbar button: Using Topos and About.
    fn help_menu(&self) {
        let anchor = {
            let ui = self.ui.borrow();
            ui.slots
                .iter()
                .find(|slot| slot.tool == Tool::Help)
                .map(|slot| w::POINT::with(slot.rect.left, slot.rect.bottom))
        };
        let Some(anchor) = anchor else {
            return;
        };
        let choice = popup(
            self.tools.hwnd(),
            anchor,
            &[
                (CMD_HELP, "Using Topos\tF1", true, None),
                (0, "", false, None),
                (CMD_ABOUT, "About Topos", true, None),
            ],
        );
        match choice {
            Some(CMD_HELP) => self.show_page(pages::Kind::Help),
            Some(CMD_ABOUT) => self.show_page(pages::Kind::About),
            _ => {}
        }
        self.peek_next_wheel();
    }

    fn show_page(&self, kind: pages::Kind) {
        let (palette, dpi) = {
            let ui = self.ui.borrow();
            (ui.palette, ui.dpi)
        };
        pages::show(kind, &self.wnd, palette, dpi, self.data_dir.as_deref());
        let _ = self.map.hwnd().SetFocus();
        self.peek_next_wheel();
    }

    // ---- map -----------------------------------------------------------

    fn map_events(&self) {
        let app = self.clone();
        self.map.on().wm_paint(move || {
            app.paint_map();
            Ok(())
        });
        let app = self.clone();
        self.map.on().wm_size(move |_| {
            let _ = app.map.hwnd().InvalidateRect(None, false);
            Ok(())
        });
        let app = self.clone();
        self.map.on().wm_mouse_move(move |p| {
            app.update_map_hover(p.coords, true);
            Ok(())
        });
        let app = self.clone();
        self.map.on().wm_mouse_leave(move || {
            if let Ok(mut ui) = app.ui.try_borrow_mut() {
                ui.map_tracking = false;
                ui.mouse = None;
                ui.hover = None;
                ui.tip = None;
                ui.target = None;
                ui.hint = None;
                ui.wheel.reset();
            }
            let _ = app.map.hwnd().KillTimer(TIP_TIMER);
            let _ = app.map.hwnd().KillTimer(WHEEL_ANCHOR_TIMER);
            let _ = app.map.hwnd().InvalidateRect(None, false);
            let _ = app.status.hwnd().InvalidateRect(None, false);
            Ok(())
        });
        // Wheel and touchpad zoom gestures: when an item is selected on the
        // current view, zoom strictly into that item and stop once reached;
        // otherwise anchor to the folder under the pointer for the gesture.
        let app = self.clone();
        self.map.on().wm(co::WM::MOUSEWHEEL, move |p| {
            app.handle_mouse_wheel(p.wparam, p.lparam);
            Ok(0)
        });
        let app = self.clone();
        self.map.on().wm(co::WM::POINTERWHEEL, move |p| {
            app.handle_pointer_wheel(p.wparam, p.lparam);
            Ok(0)
        });
        let app = self.clone();
        self.map.on().wm_timer(TIP_TIMER, move || {
            let _ = app.map.hwnd().KillTimer(TIP_TIMER);
            if let Ok(mut ui) = app.ui.try_borrow_mut()
                && ui.hover.is_some()
            {
                ui.tip = ui.mouse;
            }
            let _ = app.map.hwnd().InvalidateRect(None, false);
            Ok(())
        });
        let app = self.clone();
        self.map.on().wm_timer(WHEEL_ANCHOR_TIMER, move || {
            let remaining = {
                let Ok(mut ui) = app.ui.try_borrow_mut() else {
                    return Ok(());
                };
                ui.wheel.expire_on_timer()
            };
            match remaining {
                Some(ms) => {
                    let _ = app.map.hwnd().SetTimer(WHEEL_ANCHOR_TIMER, ms, None);
                }
                None => {
                    let _ = app.map.hwnd().KillTimer(WHEEL_ANCHOR_TIMER);
                    app.refresh_hover_hint();
                }
            }
            Ok(())
        });
        let app = self.clone();
        self.map.on().wm_l_button_down(move |p| {
            let _ = app.map.hwnd().SetFocus();
            app.select_at(p.coords);
            Ok(())
        });
        let app = self.clone();
        self.map.on().wm_r_button_down(move |p| {
            let _ = app.map.hwnd().SetFocus();
            app.select_at(p.coords);
            Ok(())
        });
        let app = self.clone();
        self.map.on().wm_l_button_dbl_clk(move |p| {
            app.zoom_at(p.coords);
            Ok(())
        });
        let app = self.clone();
        self.map.on().wm_x_button_down(move |p| {
            // The mouse's side buttons walk the history, as in a browser.
            if p.vkey_code.has(co::MK::XBUTTON1) {
                app.navigate(Nav::Back);
            } else if p.vkey_code.has(co::MK::XBUTTON2) {
                app.navigate(Nav::Forward);
            }
            Ok(())
        });
        let app = self.clone();
        self.map.on().wm_key_down(move |p| {
            app.map_key(p.vkey_code);
            Ok(())
        });
        let app = self.clone();
        self.map.on().wm_context_menu(move |p| {
            app.map_menu(p.cursor_pos);
            Ok(())
        });
    }

    /// The index path (from the scan root) of the node under a map point.
    fn node_at(&self, at: w::POINT) -> MapHit {
        self.map_path_fresh(at, treemap::path_of)
    }

    /// The index path (from the scan root) of the folder a double-click at a
    /// map point opens.
    fn folder_at(&self, at: w::POINT) -> MapHit {
        self.map_path_fresh(at, treemap::folder_of)
    }

    fn map_path_fresh(
        &self,
        at: w::POINT,
        relative: fn(&[treemap::Tile], usize) -> Option<Vec<usize>>,
    ) -> MapHit {
        match self.map_path(at, relative) {
            MapHit::Stale => {
                let _ = self.map.hwnd().InvalidateRect(None, false);
                let _ = self.map.hwnd().UpdateWindow();
                self.map_path(at, relative)
            }
            hit => hit,
        }
    }

    fn map_path(
        &self,
        at: w::POINT,
        relative: fn(&[treemap::Tile], usize) -> Option<Vec<usize>>,
    ) -> MapHit {
        let Ok(ui) = self.ui.try_borrow() else {
            return MapHit::Unavailable;
        };
        let Ok(session) = self.session.try_borrow() else {
            return MapHit::Unavailable;
        };
        let Ok(rc) = self.map.hwnd().GetClientRect() else {
            return MapHit::Unavailable;
        };
        let (Ok(width), Ok(height)) = (u32::try_from(rc.right), u32::try_from(rc.bottom)) else {
            return MapHit::Unavailable;
        };
        if width == 0 || height == 0 {
            return MapHit::Unavailable;
        }
        let classic = session.settings.classic_font;
        let line = if classic {
            ui.line_classic
        } else {
            ui.line_modern
        };
        let Some(key) = session.view_key(width, height, ui.scale(), line) else {
            return MapHit::Unavailable;
        };
        let free_total = session.free_space_drive().map(|drive| drive.total_bytes);
        let Some(cache) = ui.cache.as_ref() else {
            return MapHit::Stale;
        };
        // Never map coordinates against a stale cached layout from a previous
        // generation, zoom, resize, or display setting.
        if cache.view.key != key || cache.classic_font != classic || cache.free_total != free_total
        {
            return MapHit::Stale;
        }
        let tiles = &cache.view.tiles;
        let Some(index) = treemap::hit(tiles, at.x as f32, at.y as f32) else {
            return MapHit::Miss;
        };
        let Some(relative) = relative(tiles, index) else {
            return MapHit::Miss;
        };
        let mut path = session.zoom().to_vec();
        path.extend(relative);
        MapHit::Hit(path)
    }

    fn reset_wheel(&self) {
        if let Ok(mut ui) = self.ui.try_borrow_mut() {
            ui.wheel.reset();
        }
        let _ = self.map.hwnd().KillTimer(WHEEL_ANCHOR_TIMER);
    }

    /// Clear any active wheel/pinch gesture state when the pointer moves to a
    /// different screen position over any Topos window or child control.
    fn note_pointer_move(&self, ctrl: &w::HWND, at: w::POINT) -> bool {
        let screen_pos = ctrl.ClientToScreen(at).ok().map(|pt| (pt.x, pt.y));
        let cleared = {
            let Ok(mut ui) = self.ui.try_borrow_mut() else {
                return false;
            };
            ui.wheel.pos != screen_pos && ui.wheel.end_gesture()
        };
        if cleared {
            let _ = self.map.hwnd().KillTimer(WHEEL_ANCHOR_TIMER);
        }
        cleared
    }

    /// Clear any active wheel/pinch gesture state when the pointer leaves an
    /// off-map control or the window client area, so leaving and returning to
    /// the exact same pixel starts fresh.
    fn note_pointer_leave(&self) {
        let cleared = self
            .ui
            .try_borrow_mut()
            .is_ok_and(|mut ui| ui.wheel.end_gesture());
        if cleared {
            let _ = self.map.hwnd().KillTimer(WHEEL_ANCHOR_TIMER);
        }
    }

    /// Peek the next queued wheel message (without removing it) so we can read
    /// its exact `MSG.time` when `winsafe`'s message loop dispatches it.
    fn peek_next_wheel(&self) {
        let mut best: Option<(co::WM, usize, isize, u32)> = None;
        for wm in [co::WM::MOUSEWHEEL, co::WM::POINTERWHEEL] {
            let mut msg = w::MSG::default();
            if w::PeekMessage(
                &mut msg,
                None,
                wm.raw(),
                wm.raw(),
                co::PM::NOREMOVE | co::PM::NOYIELD,
            ) {
                let candidate = (msg.message, msg.wParam, msg.lParam, msg.time);
                let earlier = best.is_none_or(|(_, _, _, best_time)| {
                    candidate.3.wrapping_sub(best_time) >= 0x8000_0000
                });
                if earlier {
                    best = Some(candidate);
                }
            }
        }
        if let Ok(mut ui) = self.ui.try_borrow_mut() {
            ui.wheel.peeked = best;
            if best.is_none() {
                ui.wheel.queue_empty_tick = Some(w::GetTickCount64() as u32);
            }
        }
    }

    /// Discard buffered wheel remainder that pushes into an already-reached
    /// zoom limit (evaluating the current packet's gesture state directly,
    /// without letting synchronous repaint duration expire it). For an
    /// unanchored positive fractional gesture, also anchors the target folder
    /// (or the current folder as a reached anchor over a file/free space) so a
    /// subsequent relayout before the full notch cannot shift the destination.
    /// Returns whether a new anchor was saved.
    fn discard_wheel_overscroll(&self, at: Option<w::POINT>) -> bool {
        let probe = {
            let (Ok(session), Ok(mut ui)) = (self.session.try_borrow(), self.ui.try_borrow_mut())
            else {
                return false;
            };
            if ui.wheel.delta > 0 {
                let generation = session.generation();
                if ui
                    .wheel
                    .generation
                    .is_some_and(|gesture_gen| gesture_gen != generation)
                {
                    ui.wheel.clear_remainder();
                    return false;
                }
                match session.wheel_zoom_target() {
                    WheelZoomTarget::SelectedStep(_) => None,
                    WheelZoomTarget::SelectedReached => {
                        ui.wheel.clear_remainder();
                        None
                    }
                    WheelZoomTarget::Unselected => {
                        if let Some(anchor) = ui.wheel.target.as_deref() {
                            if !(anchor.len() > session.zoom().len()
                                && anchor.starts_with(session.zoom()))
                            {
                                ui.wheel.clear_remainder();
                            }
                            None
                        } else {
                            // No anchor yet (e.g. a sub-notch packet before the
                            // first full notch): resolve `at` and save an anchor
                            // immediately (deeper folder if usable, or current
                            // zoom as a reached anchor over a file/free space).
                            Some((generation, session.zoom().to_vec()))
                        }
                    }
                }
            } else if ui.wheel.delta < 0 && session.zoom().is_empty() {
                ui.wheel.clear_remainder();
                None
            } else {
                None
            }
        };
        let Some((generation, zoom)) = probe else {
            return false;
        };
        let resolved = at.and_then(|pt| match self.folder_at(pt) {
            MapHit::Hit(folder) => Some((folder.len() > zoom.len(), folder)),
            MapHit::Miss => Some((false, zoom)),
            MapHit::Stale | MapHit::Unavailable => None,
        });
        let (Ok(session), Ok(mut ui)) = (self.session.try_borrow(), self.ui.try_borrow_mut())
        else {
            return false;
        };
        match resolved {
            Some((deeper, folder))
                if session.generation() == generation
                    && ui.wheel.generation == Some(generation)
                    && ui.wheel.delta > 0 =>
            {
                ui.wheel.target = Some(folder);
                if !deeper {
                    ui.wheel.clear_remainder();
                }
                true
            }
            _ => {
                if ui.wheel.delta > 0 {
                    ui.wheel.clear_remainder();
                }
                false
            }
        }
    }

    fn refresh_hover_hint(&self) {
        let changed = {
            let (Ok(session), Ok(mut ui)) = (self.session.try_borrow(), self.ui.try_borrow_mut())
            else {
                return;
            };
            // Only replace the status hint when the map owns it, preserving
            // breadcrumb hints when keyboard shortcuts fire with the pointer
            // over the breadcrumb bar.
            if ui.crumb_hover.is_some() || ui.mouse.is_none() {
                return;
            }
            let open = ui.hover.and_then(|index| {
                let tiles = &ui.cache.as_ref()?.view.tiles;
                treemap::folder_of(tiles, index)
            });
            let hint = map_zoom_hint(&session, &ui, open.as_deref());
            let changed = ui.hint != hint;
            ui.hint = hint;
            changed
        };
        if changed {
            let _ = self.status.hwnd().InvalidateRect(None, false);
        }
    }

    fn refresh_crumb_hover(&self, screen: w::POINT) {
        let crumb_pt = self.crumbs.hwnd().ScreenToClient(screen).ok().filter(|pt| {
            self.crumbs
                .hwnd()
                .GetClientRect()
                .is_ok_and(|rc| pt.x >= 0 && pt.y >= 0 && pt.x < rc.right && pt.y < rc.bottom)
        });
        let (hover_changed, hint_changed) = {
            let Ok(mut ui) = self.ui.try_borrow_mut() else {
                return;
            };
            let hover = crumb_pt.and_then(|pt| crumb_at(&ui.crumbs, pt));
            let hover_changed = hover != ui.crumb_hover;
            let was_hovering = ui.crumb_hover.is_some();
            ui.crumb_hover = hover;
            if !was_hovering && hover.is_none() {
                return;
            }
            let crumb = hover.and_then(|index| ui.crumbs.get(index).map(|c| c.1.clone()));
            let hint = crumb.and_then(|crumb| self.crumb_hint(&crumb));
            let hint_changed = ui.hint != hint;
            ui.hint = hint;
            (hover_changed, hint_changed)
        };
        if hover_changed {
            let _ = self.crumbs.hwnd().InvalidateRect(None, false);
        }
        if hover_changed || hint_changed {
            let _ = self.status.hwnd().InvalidateRect(None, false);
        }
    }

    fn handle_mouse_wheel(&self, wparam: usize, lparam: isize) {
        let delta = i32::from((wparam >> 16) as u16 as i16);
        let is_pinch = (wparam & usize::from(co::MK::CONTROL.raw())) != 0;
        self.dispatch_wheel(co::WM::MOUSEWHEEL, wparam, delta, lparam, is_pinch, false);
    }

    fn handle_pointer_wheel(&self, wparam: usize, lparam: isize) {
        let delta = i32::from((wparam >> 16) as u16 as i16);
        let (is_pinch, _) = w::GetKeyState(co::VK::CONTROL);
        self.dispatch_wheel(co::WM::POINTERWHEEL, wparam, delta, lparam, is_pinch, true);
    }

    fn dispatch_wheel(
        &self,
        msg: co::WM,
        wparam: usize,
        delta: i32,
        lparam: isize,
        is_pinch: bool,
        force_continuous: bool,
    ) {
        let msg_tick = self
            .ui
            .try_borrow_mut()
            .ok()
            .and_then(|mut ui| {
                ui.wheel
                    .peeked
                    .take()
                    .filter(|&(m, wp, lp, _)| m == msg && wp == wparam && lp == lparam)
                    .map(|(_, _, _, time)| WheelTick::Queued(time))
            })
            .unwrap_or_else(|| WheelTick::Dispatched(w::GetTickCount64() as u32));
        if delta == 0 {
            self.peek_next_wheel();
            return;
        }
        let screen = w::POINT::with(
            i32::from(lparam as u16 as i16),
            i32::from((lparam >> 16) as u16 as i16),
        );
        // Ignore wheel events that originate while the pointer is outside
        // Topos or over another window covering Topos (including visible
        // disabled windows that `WindowFromPoint` skips).
        let top = self.wnd.hwnd();
        let belongs_to_topos =
            w::HWND::WindowFromPoint(screen).is_some_and(|hwnd| hwnd == *top || top.IsChild(&hwnd));
        if !belongs_to_topos || covered_by_disabled_window(top, screen) {
            self.peek_next_wheel();
            return;
        }
        let in_window =
            self.wnd
                .hwnd()
                .ScreenToClient(screen)
                .ok()
                .is_some_and(|pt| {
                    self.wnd.hwnd().GetClientRect().is_ok_and(|rc| {
                        pt.x >= 0 && pt.y >= 0 && pt.x < rc.right && pt.y < rc.bottom
                    })
                });
        if !in_window {
            self.peek_next_wheel();
            return;
        }
        let at = self.map.hwnd().ScreenToClient(screen).ok().filter(|pt| {
            self.map
                .hwnd()
                .GetClientRect()
                .is_ok_and(|rc| pt.x >= 0 && pt.y >= 0 && pt.x < rc.right && pt.y < rc.bottom)
        });
        self.wheel(delta, at, screen, msg_tick, is_pinch, force_continuous);
    }

    /// Whole wheel notches (and Precision Touchpad scroll / pinch gestures):
    /// up zooms strictly into the selected item when one is selected on the
    /// current view (stopping once reached), or toward the folder anchored at
    /// `at` when nothing is selected; down zooms out one level.
    fn wheel(
        &self,
        delta: i32,
        at: Option<w::POINT>,
        screen: w::POINT,
        msg_tick: WheelTick,
        is_pinch: bool,
        force_continuous: bool,
    ) {
        let current_generation = self
            .session
            .try_borrow()
            .ok()
            .map(|session| session.generation());
        let (notches, anchor_cleared) = {
            let Ok(mut ui) = self.ui.try_borrow_mut() else {
                return;
            };
            let wheel = &mut ui.wheel;
            // Never carry buffered fractional wheel deltas across a rescan.
            if wheel.delta != 0 && wheel.remainder_generation != current_generation {
                wheel.clear_remainder();
            }
            let idle = wheel.anchor_idle();
            let active = match wheel.at {
                None => false,
                Some(prev_at) => {
                    let wall_gap = prev_at.elapsed();
                    if wall_gap > Duration::from_secs(60) {
                        false
                    } else if let Some(prev_tick) = wheel.tick {
                        wheel_tick_within_idle(prev_tick, msg_tick, idle, wheel.queue_empty_tick)
                    } else {
                        wall_gap <= idle
                    }
                }
            };
            let mode_switched = active && wheel.pinch != is_pinch;
            let mut anchor_cleared = false;
            if !active || mode_switched {
                // Expire any gesture state across pauses or mode switches.
                // Expire fractional pinch movement across pauses too, while
                // letting slow unmodified high-res wheels accumulate on the
                // same scan generation (resetting only if direction reversed).
                let cleared_target = wheel.target.take().is_some();
                let cleared_gen = wheel.generation.take().is_some();
                anchor_cleared = cleared_target || cleared_gen;
                wheel.pos = None;
                let reversed = (wheel.delta > 0 && delta < 0) || (wheel.delta < 0 && delta > 0);
                if mode_switched || wheel.pinch || is_pinch || reversed {
                    wheel.clear_remainder();
                }
                wheel.continuous = force_continuous || is_pinch || delta.abs() < WHEEL_NOTCH;
                wheel.pinch = is_pinch;
            } else {
                // Keep a continuous high-res / touchpad stream in continuous
                // mode even if a fast packet exceeds a single notch.
                wheel.continuous |= force_continuous || is_pinch || delta.abs() < WHEEL_NOTCH;
            }
            let screen_pos = (screen.x, screen.y);
            if wheel.pos.is_some_and(|pos| pos != screen_pos) {
                let cleared_target = wheel.target.take().is_some();
                let cleared_gen = wheel.generation.take().is_some();
                if wheel.pinch || is_pinch {
                    wheel.clear_remainder();
                }
                if cleared_target || cleared_gen {
                    anchor_cleared = true;
                }
            }
            wheel.pos = Some(screen_pos);
            if wheel.generation.is_none() {
                wheel.generation = current_generation;
            }
            wheel.tick = Some(msg_tick);
            wheel.at = Some(Instant::now());
            wheel.delta = wheel.delta.saturating_add(delta);
            let notches = wheel.delta / WHEEL_NOTCH;
            wheel.delta -= notches * WHEEL_NOTCH;
            wheel.remainder_generation = (wheel.delta != 0).then_some(current_generation).flatten();
            (notches, anchor_cleared)
        };
        let mut did_zoom = false;
        if notches != 0 {
            if notches < 0
                && let Ok(mut ui) = self.ui.try_borrow_mut()
            {
                ui.wheel.target = None;
            }
            for _ in 0..notches.unsigned_abs() {
                let zoomed =
                    if notches > 0 {
                        let target_mode = self
                            .session
                            .try_borrow()
                            .ok()
                            .map(|session| (session.generation(), session.wheel_zoom_target()));
                        let Some((generation, mode)) = target_mode else {
                            break;
                        };
                        // A rescan finished during this gesture (whether it started
                        // selected or unselected, or replaced a selected file with
                        // a same-named folder): stop zooming in until a new gesture
                        // starts or the pointer moves.
                        let gesture_stale = self.ui.try_borrow().ok().is_some_and(|ui| {
                            ui.wheel
                                .generation
                                .is_some_and(|gesture_gen| gesture_gen != generation)
                        });
                        if gesture_stale {
                            false
                        } else {
                            match mode {
                                WheelZoomTarget::SelectedStep(_) => {
                                    if let Ok(mut ui) = self.ui.try_borrow_mut() {
                                        ui.wheel.target = None;
                                    }
                                    self.session
                                        .try_borrow_mut()
                                        .is_ok_and(|mut session| session.zoom_wheel_in(None))
                                }
                                WheelZoomTarget::SelectedReached => {
                                    if let Ok(mut ui) = self.ui.try_borrow_mut() {
                                        ui.wheel.target = None;
                                    }
                                    false
                                }
                                WheelZoomTarget::Unselected => {
                                    let existing = self
                                        .ui
                                        .try_borrow()
                                        .ok()
                                        .and_then(|ui| ui.wheel.target.clone());
                                    let folder = existing.or_else(|| {
                                        let pt = at?;
                                        match self.folder_at(pt) {
                                            MapHit::Hit(found) => {
                                                if let Ok(mut ui) = self.ui.try_borrow_mut() {
                                                    ui.wheel.target = Some(found.clone());
                                                }
                                                Some(found)
                                            }
                                            MapHit::Miss => {
                                                let zoom = self
                                                    .session
                                                    .try_borrow()
                                                    .ok()
                                                    .map(|session| session.zoom().to_vec())?;
                                                if let Ok(mut ui) = self.ui.try_borrow_mut() {
                                                    ui.wheel.target = Some(zoom);
                                                }
                                                None
                                            }
                                            MapHit::Stale | MapHit::Unavailable => None,
                                        }
                                    });
                                    match folder {
                                        Some(folder) => self.session.try_borrow_mut().is_ok_and(
                                            |mut session| session.zoom_wheel_in(Some(&folder)),
                                        ),
                                        None => false,
                                    }
                                }
                            }
                        }
                    } else {
                        self.session.try_borrow_mut().is_ok_and(|mut session| {
                            let before = session.zoom().len();
                            session.zoom_out();
                            session.zoom().len() != before
                        })
                    };
                if !zoomed {
                    if let Ok(mut ui) = self.ui.try_borrow_mut() {
                        ui.wheel.clear_remainder();
                    }
                    break;
                }
                did_zoom = true;
                // Lay the new level out before the next notch looks at it.
                self.refresh();
                let _ = self.map.hwnd().UpdateWindow();
            }
        }
        let did_anchor = self.discard_wheel_overscroll(at);
        let timer_ms = self.ui.try_borrow_mut().ok().and_then(|mut ui| {
            // Stamp `wheel.at` after any synchronous repaint so repaint latency
            // never eats into the gesture's idle window.
            ui.wheel.at = Some(Instant::now());
            if ui.wheel.delta == 0 {
                ui.wheel.remainder_generation = None;
            }
            let has_gesture_state =
                ui.wheel.target.is_some() || ui.wheel.generation.is_some() || ui.wheel.pinch;
            has_gesture_state
                .then(|| u32::try_from(ui.wheel.anchor_idle().as_millis()).unwrap_or(400) + 16)
        });
        match timer_ms {
            Some(ms) => {
                let _ = self.map.hwnd().SetTimer(WHEEL_ANCHOR_TIMER, ms, None);
            }
            None => {
                let _ = self.map.hwnd().KillTimer(WHEEL_ANCHOR_TIMER);
            }
        }
        if let Some(at) = at {
            if notches != 0 || anchor_cleared || did_anchor {
                self.update_map_hover(at, false);
            }
        } else if did_zoom {
            let _ = self.crumbs.hwnd().UpdateWindow();
            self.refresh_crumb_hover(screen);
        }
        self.peek_next_wheel();
    }

    fn select_at(&self, at: w::POINT) {
        let path = match self.node_at(at) {
            MapHit::Hit(path) => Some(path),
            MapHit::Miss => None,
            MapHit::Stale | MapHit::Unavailable => return,
        };
        if let Ok(mut session) = self.session.try_borrow_mut() {
            session.select(path);
        }
        self.reset_wheel();
        self.refresh();
        self.refresh_hover_hint();
    }

    /// Double-click: a folder zooms in; a file or a group of small files
    /// zooms to the folder holding it. Back returns.
    fn zoom_at(&self, at: w::POINT) {
        let MapHit::Hit(path) = self.folder_at(at) else {
            return;
        };
        if let Ok(mut session) = self.session.try_borrow_mut()
            && path.len() > session.zoom().len()
        {
            session.zoom_to(path);
        }
        self.reset_wheel();
        self.refresh();
        self.update_map_hover(at, false);
    }

    fn map_key(&self, key: co::VK) {
        match key {
            co::VK::BACK => self.run_tool(Tool::ZoomOut),
            co::VK::RETURN => self.run_tool(Tool::ZoomIn),
            co::VK::LEFT => self.move_selection(Direction::Left),
            co::VK::RIGHT => self.move_selection(Direction::Right),
            co::VK::UP => self.move_selection(Direction::Up),
            co::VK::DOWN => self.move_selection(Direction::Down),
            co::VK::HOME => self.run_tool(Tool::ZoomFull),
            co::VK::DELETE => self.delete(),
            co::VK::F5 => {
                if let Ok(mut session) = self.session.try_borrow_mut() {
                    session.reload();
                    session.refresh_drives();
                }
                self.reset_wheel();
                self.ensure_polling();
                self.refresh();
                self.refresh_hover_hint();
            }
            co::VK::ESCAPE => {
                let (shift, _) = w::GetKeyState(co::VK::SHIFT);
                if let Ok(mut session) = self.session.try_borrow_mut() {
                    if !shift && session.is_scanning() {
                        session.stop_scan();
                    } else {
                        session.select(None);
                    }
                }
                self.reset_wheel();
                self.refresh();
                self.refresh_hover_hint();
            }
            _ => {}
        }
    }

    /// Right-click menu, at the pointer (or the map's corner when opened from
    /// the keyboard, which reports -1, -1).
    fn map_menu(&self, screen: w::POINT) {
        let (selected, can_in, can_out, can_delete) = {
            let session = self.session.borrow();
            let selected = session.selected().is_some();
            (
                selected,
                session.can_zoom_in(),
                !session.zoom().is_empty(),
                session.can_delete(),
            )
        };
        let at = if screen.x == -1 && screen.y == -1 {
            w::POINT::with(8, 8)
        } else {
            self.map
                .hwnd()
                .ScreenToClient(screen)
                .unwrap_or(w::POINT::with(8, 8))
        };
        let choice = popup(
            self.map.hwnd(),
            at,
            &[
                (CMD_OPEN, "Run or Open", selected, None),
                (CMD_REVEAL, "Show in Explorer", selected, None),
                (0, "", false, None),
                (CMD_ZOOM_IN, "Zoom In", can_in, None),
                (CMD_ZOOM_OUT, "Zoom Out", can_out, None),
                (CMD_CLEAR_SELECT, "Clear Selection", selected, None),
                (0, "", false, None),
                (CMD_DELETE, "Delete to Recycle Bin…", can_delete, None),
            ],
        );
        match choice {
            Some(CMD_OPEN) => self.open_selected(false),
            Some(CMD_REVEAL) => self.open_selected(true),
            Some(CMD_ZOOM_IN) => self.run_tool(Tool::ZoomIn),
            Some(CMD_ZOOM_OUT) => self.run_tool(Tool::ZoomOut),
            Some(CMD_CLEAR_SELECT) => {
                if let Ok(mut session) = self.session.try_borrow_mut() {
                    session.select(None);
                }
                self.reset_wheel();
                self.refresh();
                self.refresh_hover_hint();
            }
            Some(CMD_DELETE) => self.delete(),
            _ => {}
        }
        self.peek_next_wheel();
    }

    fn update_map_hover(&self, at: w::POINT, pointer_moved: bool) {
        if pointer_moved {
            self.note_pointer_move(self.map.hwnd(), at);
        }
        let Ok(mut ui) = self.ui.try_borrow_mut() else {
            return;
        };
        if !ui.map_tracking {
            ui.map_tracking = track_leave(self.wnd.hwnd(), self.map.ctrl_id());
        }
        ui.mouse = Some((at.x, at.y));
        let hover = ui
            .cache
            .as_ref()
            .and_then(|cache| treemap::hit(&cache.view.tiles, at.x as f32, at.y as f32));
        let open = hover.and_then(|index| {
            let tiles = &ui.cache.as_ref()?.view.tiles;
            treemap::folder_of(tiles, index)
        });
        let hint = match self.session.try_borrow() {
            Ok(session) => map_zoom_hint(&session, &ui, open.as_deref()),
            Err(_) => ui.hint.clone(),
        };
        let hover_changed = hover != ui.hover;
        let hint_changed = ui.hint != hint;
        if hover_changed {
            ui.hover = hover;
            ui.tip = None;
            // What a double-click here would open: outlined on the map and
            // named in the status row.
            ui.target = open.as_ref().and_then(|open| {
                let tiles = &ui.cache.as_ref()?.view.tiles;
                treemap::find(tiles, open)
            });
        }
        ui.hint = hint;
        drop(ui);
        let hwnd = self.map.hwnd();
        if hover_changed {
            let _ = hwnd.KillTimer(TIP_TIMER);
            if hover.is_some() {
                let _ = hwnd.SetTimer(TIP_TIMER, TIP_DELAY_MS, None);
            }
            let _ = hwnd.InvalidateRect(None, false);
        }
        if hover_changed || hint_changed {
            let _ = self.status.hwnd().InvalidateRect(None, false);
        }
    }

    fn paint_map(&self) {
        let hint_changed = {
            let hwnd = self.map.hwnd();
            let Ok(hdc) = hwnd.BeginPaint() else {
                return;
            };
            // Borrowed elsewhere means a dialog or menu loop is painting under
            // a command; the command refreshes the map when it finishes.
            let (Ok(session), Ok(mut ui)) = (self.session.try_borrow(), self.ui.try_borrow_mut())
            else {
                return;
            };
            paint_map(&hdc, hwnd, &session, &mut ui).unwrap_or(false)
        };
        if hint_changed {
            let _ = self.status.hwnd().InvalidateRect(None, false);
        }
        // Peek only after `EndPaint` so `PeekMessage` cannot dispatch sent
        // messages inside `BeginPaint`/`EndPaint`.
        self.peek_next_wheel();
    }

    // ---- toolbar -------------------------------------------------------

    fn tools_events(&self) {
        let app = self.clone();
        self.tools.on().wm_paint(move || {
            app.paint_tools();
            Ok(())
        });
        let app = self.clone();
        self.tools.on().wm_mouse_move(move |p| {
            app.note_pointer_move(app.tools.hwnd(), p.coords);
            let Ok(mut ui) = app.ui.try_borrow_mut() else {
                return Ok(());
            };
            if !ui.tools_tracking {
                ui.tools_tracking = track_leave(app.wnd.hwnd(), app.tools.ctrl_id());
            }
            let hover = toolbar::hit(&ui.slots, p.coords.x, p.coords.y);
            if hover != ui.pointer.hover {
                ui.pointer.hover = hover;
                drop(ui);
                let _ = app.tools.hwnd().InvalidateRect(None, false);
            }
            Ok(())
        });
        let app = self.clone();
        self.tools.on().wm_mouse_leave(move || {
            if let Ok(mut ui) = app.ui.try_borrow_mut() {
                ui.tools_tracking = false;
                ui.pointer = Pointer::default();
            }
            app.note_pointer_leave();
            let _ = app.tools.hwnd().InvalidateRect(None, false);
            Ok(())
        });
        let app = self.clone();
        self.tools.on().wm_l_button_down(move |p| {
            if let Ok(mut ui) = app.ui.try_borrow_mut() {
                ui.pointer.pressed = toolbar::hit(&ui.slots, p.coords.x, p.coords.y);
            }
            let _ = app.tools.hwnd().InvalidateRect(None, false);
            Ok(())
        });
        let app = self.clone();
        self.tools.on().wm_l_button_up(move |p| {
            let clicked = match app.ui.try_borrow_mut() {
                Ok(mut ui) => {
                    let pressed = ui.pointer.pressed.take();
                    let here = toolbar::hit(&ui.slots, p.coords.x, p.coords.y);
                    pressed.filter(|tool| Some(*tool) == here)
                }
                Err(_) => None,
            };
            let _ = app.tools.hwnd().InvalidateRect(None, false);
            if let Some(tool) = clicked {
                let enabled = app
                    .session
                    .try_borrow()
                    .is_ok_and(|session| toolbar::face(tool, &session).enabled);
                if enabled {
                    app.run_tool(tool);
                }
            }
            Ok(())
        });
    }

    fn paint_tools(&self) {
        let hwnd = self.tools.hwnd();
        let Ok(hdc) = hwnd.BeginPaint() else {
            return;
        };
        let (Ok(session), Ok(mut ui)) = (self.session.try_borrow(), self.ui.try_borrow_mut())
        else {
            return;
        };
        let _ = buffered(&hdc, hwnd, |dc, rc| {
            let ui = &mut *ui;
            gdi::fill(dc, rc, ui.palette.face);
            if let Ok(_font) = dc.SelectObject(&*ui.fonts.ui) {
                ui.slots = toolbar::place(rc.bottom, ui.dpi, &session, |label| {
                    dc.GetTextExtentPoint32(label).map_or(0, |size| size.cx)
                });
            }
            toolbar::paint(
                dc, &ui.fonts, ui.dpi, &ui.slots, &session, ui.pointer, ui.palette,
            );
        });
    }

    // ---- breadcrumb ------------------------------------------------------

    fn crumbs_events(&self) {
        let app = self.clone();
        self.crumbs.on().wm_paint(move || {
            app.paint_crumbs();
            Ok(())
        });
        let app = self.clone();
        self.crumbs.on().wm_mouse_move(move |p| {
            app.note_pointer_move(app.crumbs.hwnd(), p.coords);
            let Ok(mut ui) = app.ui.try_borrow_mut() else {
                return Ok(());
            };
            if !ui.crumbs_tracking {
                ui.crumbs_tracking = track_leave(app.wnd.hwnd(), app.crumbs.ctrl_id());
            }
            let hover = crumb_at(&ui.crumbs, p.coords);
            if hover != ui.crumb_hover {
                ui.crumb_hover = hover;
                // The buttons have no labels: the status row says where each
                // one goes (and the keys that do the same).
                let crumb = hover.and_then(|index| ui.crumbs.get(index).map(|c| c.1.clone()));
                ui.hint = crumb.and_then(|crumb| app.crumb_hint(&crumb));
                drop(ui);
                let _ = app.crumbs.hwnd().InvalidateRect(None, false);
                let _ = app.status.hwnd().InvalidateRect(None, false);
            }
            Ok(())
        });
        let app = self.clone();
        self.crumbs.on().wm_mouse_leave(move || {
            if let Ok(mut ui) = app.ui.try_borrow_mut() {
                ui.crumbs_tracking = false;
                ui.crumb_hover = None;
                ui.crumb_pressed = None;
                ui.hint = None;
            }
            app.note_pointer_leave();
            let _ = app.crumbs.hwnd().InvalidateRect(None, false);
            let _ = app.status.hwnd().InvalidateRect(None, false);
            Ok(())
        });
        let app = self.clone();
        self.crumbs.on().wm_l_button_down(move |p| {
            if let Ok(mut ui) = app.ui.try_borrow_mut() {
                ui.crumb_pressed = crumb_at(&ui.crumbs, p.coords);
            }
            let _ = app.crumbs.hwnd().InvalidateRect(None, false);
            Ok(())
        });
        let app = self.clone();
        self.crumbs.on().wm_l_button_up(move |p| {
            let target = app.ui.try_borrow_mut().ok().and_then(|mut ui| {
                ui.crumb_pressed = None;
                crumb_at(&ui.crumbs, p.coords)
                    .and_then(|index| ui.crumbs.get(index).map(|c| c.1.clone()))
            });
            let _ = app.crumbs.hwnd().InvalidateRect(None, false);
            match target {
                Some(Crumb::Back) => app.navigate(Nav::Back),
                Some(Crumb::Forward) => app.navigate(Nav::Forward),
                Some(Crumb::Home) => app.navigate(Nav::Home),
                Some(Crumb::Zoom(path)) => {
                    if let Ok(mut session) = app.session.try_borrow_mut() {
                        session.zoom_to(path);
                    }
                    app.reset_wheel();
                    app.refresh();
                    app.refresh_hover_hint();
                }
                None => {}
            }
            Ok(())
        });
    }

    /// The status line for a breadcrumb button or link under the pointer.
    fn crumb_hint(&self, crumb: &Crumb) -> Option<String> {
        let session = self.session.try_borrow().ok()?;
        Some(match crumb {
            Crumb::Back => format!(
                "Back to {}  ·  Alt+Left or mouse Back",
                session.folder_label(session.back_target()?)?
            ),
            Crumb::Forward => format!(
                "Forward to {}  ·  Alt+Right or mouse Forward",
                session.folder_label(session.forward_target()?)?
            ),
            Crumb::Home => format!("Show all of {}  ·  Home key", session.folder_label(&[])?),
            Crumb::Zoom(path) => format!("Open {}", session.folder_label(path)?),
        })
    }

    fn paint_crumbs(&self) {
        let hwnd = self.crumbs.hwnd();
        let Ok(hdc) = hwnd.BeginPaint() else {
            return;
        };
        let (Ok(session), Ok(mut ui)) = (self.session.try_borrow(), self.ui.try_borrow_mut())
        else {
            return;
        };
        let _ = buffered(&hdc, hwnd, |dc, rc| {
            let ui = &mut *ui;
            gdi::fill(dc, rc, ui.palette.face);
            // The row's bottom edge: a hairline, or while Topos is scanning
            // or deleting, a progress bar across the whole window.
            let thickness = if session.activity().is_some() {
                ui.px(3)
            } else {
                1
            };
            let edge = w::RECT {
                top: rc.bottom - thickness,
                ..rc
            };
            gdi::fill(dc, edge, ui.palette.rule);
            if let Some(activity) = session.activity() {
                paint_progress(dc, edge, ui, activity);
            }
            ui.crumbs = paint_crumbs(dc, rc, ui, &session);
        });
    }

    // ---- drive field ---------------------------------------------------

    fn drives_events(&self) {
        let app = self.clone();
        self.drives.on().wm_paint(move || {
            app.paint_drives();
            Ok(())
        });
        let app = self.clone();
        self.drives.on().wm_mouse_move(move |p| {
            app.note_pointer_move(app.drives.hwnd(), p.coords);
            let Ok(mut ui) = app.ui.try_borrow_mut() else {
                return Ok(());
            };
            if !ui.drives_tracking {
                ui.drives_tracking = track_leave(app.wnd.hwnd(), app.drives.ctrl_id());
            }
            if !ui.drives_hover {
                ui.drives_hover = true;
                drop(ui);
                let _ = app.drives.hwnd().InvalidateRect(None, false);
            }
            Ok(())
        });
        let app = self.clone();
        self.drives.on().wm_mouse_leave(move || {
            if let Ok(mut ui) = app.ui.try_borrow_mut() {
                ui.drives_tracking = false;
                ui.drives_hover = false;
            }
            app.note_pointer_leave();
            let _ = app.drives.hwnd().InvalidateRect(None, false);
            Ok(())
        });
        let app = self.clone();
        self.drives.on().wm_l_button_down(move |_| {
            app.drive_menu();
            Ok(())
        });
    }

    /// The drive field: the current drive or folder in an input-like box
    /// with a drop-down chevron.
    fn paint_drives(&self) {
        let hwnd = self.drives.hwnd();
        let Ok(hdc) = hwnd.BeginPaint() else {
            return;
        };
        let Ok(ui) = self.ui.try_borrow() else {
            return;
        };
        let _ = buffered(&hdc, hwnd, |dc, client| {
            let palette = ui.palette;
            gdi::fill(dc, client, palette.face);
            let rc = drive_field(client, &ui);
            gdi::fill(dc, rc, palette.field);
            let edge = if ui.drives_hover {
                palette.down_edge
            } else {
                palette.field_edge
            };
            gdi::outline(dc, rc, 1, edge);
            let _ = dc.SetBkMode(co::BKMODE::TRANSPARENT);
            let _ = dc.SetTextColor(gdi::colorref(palette.text));
            let chevron = ui.px(22);
            let text = ui
                .shown
                .drive_index
                .and_then(|index| usize::try_from(index).ok())
                .and_then(|index| ui.shown.drives.get(index))
                .map_or("No drive", String::as_str);
            let single = co::DT::SINGLELINE | co::DT::VCENTER;
            if let Ok(_font) = dc.SelectObject(&*ui.fonts.ui) {
                gdi::text(
                    dc,
                    text,
                    w::RECT {
                        left: rc.left + ui.px(6),
                        right: rc.right - chevron,
                        ..rc
                    },
                    co::DT::LEFT | single | co::DT::END_ELLIPSIS,
                );
            }
            if let Ok(_font) = dc.SelectObject(&*ui.fonts.chevron) {
                // Segoe MDL2 Assets: ChevronDown.
                gdi::text(
                    dc,
                    "\u{E70D}",
                    w::RECT {
                        left: rc.right - chevron,
                        ..rc
                    },
                    co::DT::CENTER | single,
                );
            }
        });
    }

    // ---- status row ----------------------------------------------------

    fn status_events(&self) {
        let app = self.clone();
        self.status.on().wm_paint(move || {
            app.paint_status();
            Ok(())
        });
        let app = self.clone();
        self.status.on().wm_mouse_move(move |p| {
            if let Ok(mut ui) = app.ui.try_borrow_mut()
                && !ui.status_tracking
            {
                ui.status_tracking = track_leave(app.wnd.hwnd(), app.status.ctrl_id());
            }
            app.note_pointer_move(app.status.hwnd(), p.coords);
            Ok(())
        });
        let app = self.clone();
        self.status.on().wm_mouse_leave(move || {
            if let Ok(mut ui) = app.ui.try_borrow_mut() {
                ui.status_tracking = false;
            }
            app.note_pointer_leave();
            Ok(())
        });
    }

    /// The status row: what is happening on the left, the scan's totals in
    /// a fixed column on the right, a hairline above both.
    fn paint_status(&self) {
        let hwnd = self.status.hwnd();
        let Ok(hdc) = hwnd.BeginPaint() else {
            return;
        };
        let Ok(ui) = self.ui.try_borrow() else {
            return;
        };
        let _ = buffered(&hdc, hwnd, |dc, rc| {
            let palette = ui.palette;
            gdi::fill(dc, rc, palette.face);
            gdi::fill(
                dc,
                w::RECT {
                    bottom: rc.top + 1,
                    ..rc
                },
                palette.rule,
            );
            let pad = ui.px(8);
            let totals_w = ui.px(380).min(rc.right / 2);
            let split = rc.right - totals_w;
            gdi::fill(
                dc,
                w::RECT {
                    left: split,
                    right: split + 1,
                    top: rc.top + ui.px(4),
                    bottom: rc.bottom - ui.px(4),
                },
                palette.rule,
            );
            let _ = dc.SetBkMode(co::BKMODE::TRANSPARENT);
            let _ = dc.SetTextColor(gdi::colorref(palette.text));
            let single = co::DT::SINGLELINE | co::DT::VCENTER | co::DT::END_ELLIPSIS;
            if let Ok(_font) = dc.SelectObject(&*ui.fonts.ui) {
                let row = w::RECT {
                    top: rc.top + 1,
                    ..rc
                };
                // While the pointer is on the map, the row says what a
                // double-click and the wheel would open there.
                let left = ui.hint.as_deref().unwrap_or(&ui.shown.status[0]);
                gdi::text(
                    dc,
                    left,
                    w::RECT {
                        left: pad,
                        right: split - pad,
                        ..row
                    },
                    co::DT::LEFT | single,
                );
                gdi::text(
                    dc,
                    &ui.shown.status[1],
                    w::RECT {
                        left: split + pad,
                        right: rc.right - pad,
                        ..row
                    },
                    co::DT::LEFT | single,
                );
            }
        });
    }
}

/// The drive list's items (drives with free space, plus the scanned folder
/// when it is not a drive) and which one is current.
fn drive_items(session: &Session) -> (Vec<String>, Option<u32>) {
    let mut items: Vec<String> = session
        .drives()
        .iter()
        .map(|drive| {
            format!(
                "{}   {} free of {}",
                drive.mount,
                pretty_bytes(drive.free_bytes),
                pretty_bytes(drive.total_bytes)
            )
        })
        .collect();
    let target = session.target();
    let mut index = target.and_then(|target| {
        session
            .drives()
            .iter()
            .position(|drive| Path::new(&drive.mount) == target)
    });
    // A folder from the command line: name it (the breadcrumb shows its
    // whole path; a narrow list would cut the path off).
    if index.is_none()
        && let Some(target) = target
    {
        index = Some(items.len());
        let name = target.file_name().map_or_else(
            || target.display().to_string(),
            |name| name.to_string_lossy().into_owned(),
        );
        items.push(format!("Folder: {name}"));
    }
    (items, index.and_then(|index| u32::try_from(index).ok()))
}

/// Whether Windows apps are set to dark (`AppsUseLightTheme` is 0). A
/// missing or unreadable value means light, the Windows default.
fn system_wants_dark() -> bool {
    let value = w::HKEY::CURRENT_USER.RegGetValue(
        Some(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
        Some("AppsUseLightTheme"),
        co::RRF::RT_REG_DWORD,
    );
    matches!(value, Ok(w::RegistryValue::Dword(0)))
}

/// A step through where the map has been.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Nav {
    Back,
    Forward,
    Up,
    /// The whole scanned drive or folder.
    Home,
}

/// Explorer's history keys — Alt+Left (Back), Alt+Right (Forward), Alt+Up
/// (up one level) — and F1 for help. An accelerator table turns them into
/// commands before the map sees them, so Alt with any other key (Alt+F4)
/// keeps its default.
fn accelerators() -> Option<w::guard::DestroyAcceleratorTableGuard> {
    let alt = co::ACCELF::VIRTKEY | co::ACCELF::ALT;
    w::HACCEL::CreateAcceleratorTable(&[
        w::ACCEL {
            fVirt: alt,
            key: co::VK::LEFT,
            cmd: ACC_BACK,
        },
        w::ACCEL {
            fVirt: alt,
            key: co::VK::RIGHT,
            cmd: ACC_FORWARD,
        },
        w::ACCEL {
            fVirt: alt,
            key: co::VK::UP,
            cmd: ACC_UP,
        },
        w::ACCEL {
            fVirt: co::ACCELF::VIRTKEY,
            key: co::VK::F1,
            cmd: ACC_HELP,
        },
    ])
    .ok()
}

/// The drive field inside the drive control: 220 pixels (at 96 dpi) wide
/// from a small margin, 24 high, centred in the toolbar row.
fn drive_field(client: w::RECT, ui: &Ui) -> w::RECT {
    let height = ui.px(24);
    let top = ((client.bottom - height) / 2).max(0);
    w::RECT {
        left: ui.px(6),
        top,
        right: ui.px(6) + ui.px(220),
        bottom: top + height,
    }
}

/// Ask for a `WM_MOUSELEAVE` when the pointer leaves `hwnd`. Returns whether
/// tracking started.
fn track_leave_hwnd(hwnd: w::HWND) -> bool {
    let mut tme = w::TRACKMOUSEEVENT::default();
    tme.dwFlags = co::TME::LEAVE;
    tme.hwndTrack = hwnd;
    w::TrackMouseEvent(&mut tme).is_ok()
}

/// Ask for a `WM_MOUSELEAVE` when the pointer leaves the child `ctrl_id` of
/// `parent`. Returns whether tracking started.
fn track_leave(parent: &w::HWND, ctrl_id: u16) -> bool {
    let Ok(hwnd) = parent.GetDlgItem(ctrl_id) else {
        return false;
    };
    track_leave_hwnd(hwnd)
}

/// Show a popup menu at `at` (client coordinates of `hwnd`) and return the
/// chosen command. Items are (id, text, enabled, checked); id 0 is a
/// separator. The menu runs its own message loop: call with nothing
/// borrowed.
fn popup(hwnd: &w::HWND, at: w::POINT, items: &[(u16, &str, bool, Option<bool>)]) -> Option<u16> {
    let mut menu = w::HMENU::CreatePopupMenu().ok()?;
    for &(id, text, enabled, checked) in items {
        let item = if id == 0 {
            w::MenuItem::Separator
        } else {
            w::MenuItem::Entry { cmd_id: id, text }
        };
        let _ = menu.append_item(&[item]);
        if id != 0 {
            let _ = menu.EnableMenuItem(w::IdPos::Id(id), enabled);
            if let Some(checked) = checked {
                let _ = menu.CheckMenuItem(w::IdPos::Id(id), checked);
            }
        }
    }
    let screen = hwnd.ClientToScreen(at).ok();
    let choice = screen.and_then(|screen| {
        menu.TrackPopupMenu(co::TPM::RETURNCMD | co::TPM::RIGHTBUTTON, screen, hwnd)
            .ok()
            .flatten()
    });
    let _ = menu.DestroyMenu();
    choice.and_then(|id| u16::try_from(id).ok())
}

/// Paint through a back buffer the size of `hwnd`'s client area, then copy
/// it to `hdc` in one go (no flicker).
fn buffered(hdc: &w::HDC, hwnd: &w::HWND, draw: impl FnOnce(&w::HDC, w::RECT)) -> w::SysResult<()> {
    let rc = hwnd.GetClientRect()?;
    if rc.right <= 0 || rc.bottom <= 0 {
        return Ok(());
    }
    let size = w::SIZE::with(rc.right, rc.bottom);
    let mem = hdc.CreateCompatibleDC()?;
    let back = hdc.CreateCompatibleBitmap(size.cx, size.cy)?;
    let _back = mem.SelectObject(&*back)?;
    draw(&mem, rc);
    hdc.BitBlt(
        w::POINT::default(),
        size,
        &mem,
        w::POINT::default(),
        co::ROP::SRCCOPY,
    )
}

fn crumb_at(crumbs: &[(w::RECT, Crumb)], at: w::POINT) -> Option<usize> {
    crumbs.iter().position(|(rc, _)| {
        at.x >= rc.left && at.x < rc.right && at.y >= rc.top && at.y < rc.bottom
    })
}

/// Draw the breadcrumb row: Back and Forward arrows, the ancestors as
/// links, the zoomed folder in bold with its size, and — when files are
/// coloured by type — the colour legend at the right end. Returns where each
/// link and arrow is.
fn paint_crumbs(dc: &w::HDC, rc: w::RECT, ui: &Ui, session: &Session) -> Vec<(w::RECT, Crumb)> {
    let _ = dc.SetBkMode(co::BKMODE::TRANSPARENT);
    let palette = ui.palette;
    let mut links = Vec::new();
    let mut x = ui.px(4);
    // Back, Forward, and Home: Segoe MDL2 Assets symbols at the toolbar's
    // size, on buttons the height of the row; grey when there is nowhere to
    // go.
    let size = ui.px(30).min(rc.bottom - rc.top - ui.px(2));
    let top = rc.top + (rc.bottom - 1 - rc.top - size) / 2;
    for (glyph, crumb, enabled) in [
        ('\u{E72B}', Crumb::Back, session.can_go_back()),
        ('\u{E72A}', Crumb::Forward, session.can_go_forward()),
        ('\u{E80F}', Crumb::Home, !session.zoom().is_empty()),
    ] {
        let cell = w::RECT {
            left: x,
            top,
            right: x + size,
            bottom: top + size,
        };
        let index = links.len();
        let pressed = enabled && ui.crumb_pressed == Some(index);
        let hovered = enabled && ui.crumb_hover == Some(index);
        if pressed {
            gdi::fill(dc, cell, palette.down_fill);
            gdi::outline(dc, cell, 1, palette.down_edge);
        } else if hovered {
            gdi::fill(dc, cell, palette.hover_fill);
            gdi::outline(dc, cell, 1, palette.hover_edge);
        }
        if let Ok(_font) = dc.SelectObject(&*ui.fonts.icons) {
            let ink = if enabled {
                palette.text
            } else {
                palette.disabled
            };
            let _ = dc.SetTextColor(gdi::colorref(ink));
            gdi::text(
                dc,
                &glyph.to_string(),
                cell,
                co::DT::CENTER | co::DT::VCENTER | co::DT::SINGLELINE,
            );
        }
        if enabled {
            links.push((cell, crumb));
        }
        x = cell.right + ui.px(2);
    }
    // A hairline between the buttons and the path.
    x += ui.px(4);
    gdi::fill(
        dc,
        w::RECT {
            left: x,
            top: rc.top + ui.px(7),
            right: x + 1,
            bottom: rc.bottom - ui.px(7),
        },
        palette.rule,
    );
    x += ui.px(10);
    let row = w::RECT {
        bottom: rc.bottom - 1,
        ..rc
    };
    let draw = |text: &str, font: &w::HFONT, color: Rgb, x: &mut i32| -> w::RECT {
        let Ok(_font) = dc.SelectObject(font) else {
            return w::RECT::default();
        };
        let width = dc.GetTextExtentPoint32(text).map_or(0, |size| size.cx);
        let cell = w::RECT {
            left: *x,
            right: (*x + width).min(rc.right),
            ..row
        };
        let _ = dc.SetTextColor(gdi::colorref(color));
        gdi::text(
            dc,
            text,
            cell,
            co::DT::LEFT | co::DT::VCENTER | co::DT::SINGLELINE,
        );
        *x += width;
        cell
    };
    let crumbs = session.breadcrumb();
    if crumbs.is_empty() {
        let text = session.target().map_or_else(
            || String::from("No drive"),
            |target| target.display().to_string(),
        );
        draw(&text, &ui.fonts.ui, palette.muted, &mut x);
        return links;
    }
    let last = crumbs.len() - 1;
    for (index, (name, path)) in crumbs.into_iter().enumerate() {
        if index > 0 {
            draw("  ›  ", &ui.fonts.ui, palette.muted, &mut x);
        }
        if index == last {
            draw(&name, &ui.fonts.ui_bold, palette.text, &mut x);
        } else {
            let font = if ui.crumb_hover == Some(links.len()) {
                &ui.fonts.link
            } else {
                &ui.fonts.ui
            };
            let cell = draw(&name, font, palette.link, &mut x);
            links.push((cell, Crumb::Zoom(path)));
        }
    }
    if let Some(node) = session
        .scanned()
        .and_then(|scanned| scanned.tree.node_at(session.zoom()))
    {
        let text = format!(
            "   {}  ·  {}",
            pretty_bytes(node.size()),
            exact_bytes(node.size())
        );
        draw(&text, &ui.fonts.ui, palette.muted, &mut x);
    }
    if let Some(when) = session.stale_since().and_then(format::local_time) {
        let note = if session.is_scanning() {
            format!("   ·   last scan, from {when}; rescanning")
        } else {
            format!("   ·   last scan, from {when}")
        };
        draw(&note, &ui.fonts.ui, palette.stale, &mut x);
    }
    if session.settings.color_by_type {
        draw_legend(dc, rc, x, ui);
    }
    links
}

/// The colours by file type, right-aligned in the breadcrumb row: a swatch
/// and a name each. Left out when the row has no room after the crumbs.
fn draw_legend(dc: &w::HDC, rc: w::RECT, used: i32, ui: &Ui) {
    let Ok(_font) = dc.SelectObject(&*ui.fonts.ui) else {
        return;
    };
    let (swatch, gap, spacing) = (ui.px(10), ui.px(4), ui.px(12));
    let entries: Vec<(Rgb, &str, i32)> = FileType::ALL
        .into_iter()
        .map(|kind| {
            let label = kind.label();
            let width = dc.GetTextExtentPoint32(label).map_or(0, |size| size.cx);
            (ui.palette.types[kind as usize], label, width)
        })
        .collect();
    let total: i32 = entries
        .iter()
        .map(|(_, _, width)| swatch + gap + width + spacing)
        .sum();
    let mut x = rc.right - ui.px(8) - total + spacing;
    if x < used + ui.px(24) {
        return;
    }
    let middle = (rc.top + rc.bottom - 1) / 2;
    let _ = dc.SetTextColor(gdi::colorref(ui.palette.muted));
    for (color, label, width) in entries {
        let square = w::RECT {
            left: x,
            top: middle - swatch / 2,
            right: x + swatch,
            bottom: middle - swatch / 2 + swatch,
        };
        gdi::fill(dc, square, color);
        gdi::outline(dc, square, 1, ui.palette.border);
        x += swatch + gap;
        gdi::text(
            dc,
            label,
            w::RECT {
                left: x,
                right: x + width,
                bottom: rc.bottom - 1,
                ..rc
            },
            co::DT::LEFT | co::DT::VCENTER | co::DT::SINGLELINE,
        );
        x += width + spacing;
    }
}

enum FolderMountCheck {
    Mounted,
    NotMounted,
    Failed,
}

fn resolve_volume_identity(path: &Path) -> Option<(String, u32)> {
    let mount = w::GetVolumePathName(&path.to_string_lossy()).ok()?;
    let mut serial = 0_u32;
    w::GetVolumeInformation(Some(&mount), None, Some(&mut serial), None, None, None).ok()?;
    Some((mount, serial))
}

fn check_folder_mount(mount: &str) -> FolderMountCheck {
    match w::GetDriveType(Some(mount)) {
        co::DRIVE::FIXED | co::DRIVE::REMOVABLE => {}
        co::DRIVE::UNKNOWN => return FolderMountCheck::Failed,
        _ => return FolderMountCheck::NotMounted,
    }
    match w::GetVolumePathName(mount) {
        Ok(vol) => {
            if topos::session::mounts_equal(
                vol.trim_end_matches('\\'),
                mount.trim_end_matches('\\'),
            ) {
                FolderMountCheck::Mounted
            } else {
                FolderMountCheck::NotMounted
            }
        }
        Err(co::ERROR::FILENAME_EXCED_RANGE) => FolderMountCheck::Failed,
        Err(
            co::ERROR::FILE_NOT_FOUND
            | co::ERROR::PATH_NOT_FOUND
            | co::ERROR::NOT_READY
            | co::ERROR::NO_MEDIA_IN_DRIVE
            | co::ERROR::DEVICE_NOT_CONNECTED
            | co::ERROR::INVALID_DRIVE
            | co::ERROR::BAD_UNIT,
        ) => FolderMountCheck::NotMounted,
        Err(_) => FolderMountCheck::Failed,
    }
}

/// Query one drive's total and free bytes directly via `GetDiskFreeSpaceEx` on
/// a background worker, touching only that volume. For non-letter NTFS folder
/// mounts, validates off-thread that the directory is still a volume mount
/// point before querying free space so an unmounted folder never reports its
/// parent volume's capacity. Distinguishes confirmed media removal / unmounted
/// paths (`Unavailable`) from transient or permission errors (`Failed`).
fn probe_mount_space(mount: &str) -> MountProbeResult {
    if !is_drive_letter_root(mount) {
        match check_folder_mount(mount) {
            FolderMountCheck::Mounted => {}
            FolderMountCheck::NotMounted => return MountProbeResult::Unavailable,
            FolderMountCheck::Failed => return MountProbeResult::Failed,
        }
    }
    let mut total_bytes = 0;
    let mut free_bytes = 0;
    match w::GetDiskFreeSpaceEx(
        Some(mount),
        None,
        Some(&mut total_bytes),
        Some(&mut free_bytes),
    ) {
        Ok(()) if total_bytes > 0 => {
            let mut serial = 0_u32;
            let volume_id = match w::GetVolumeInformation(
                Some(mount),
                None,
                Some(&mut serial),
                None,
                None,
                None,
            ) {
                Ok(()) => Some(serial),
                Err(
                    co::ERROR::NOT_READY
                    | co::ERROR::NO_MEDIA_IN_DRIVE
                    | co::ERROR::DEVICE_NOT_CONNECTED
                    | co::ERROR::PATH_NOT_FOUND
                    | co::ERROR::INVALID_DRIVE
                    | co::ERROR::BAD_UNIT
                    | co::ERROR::UNRECOGNIZED_MEDIA,
                ) => return MountProbeResult::Unavailable,
                Err(_) => None,
            };
            MountProbeResult::Available {
                drive: scanner::DriveInfo {
                    mount: mount.to_owned(),
                    total_bytes,
                    free_bytes,
                },
                volume_id,
            }
        }
        Ok(()) => MountProbeResult::Failed,
        Err(
            co::ERROR::NOT_READY
            | co::ERROR::NO_MEDIA_IN_DRIVE
            | co::ERROR::DEVICE_NOT_CONNECTED
            | co::ERROR::PATH_NOT_FOUND
            | co::ERROR::INVALID_DRIVE
            | co::ERROR::BAD_UNIT
            | co::ERROR::UNRECOGNIZED_MEDIA,
        ) => MountProbeResult::Unavailable,
        Err(_) => MountProbeResult::Failed,
    }
}

fn is_drive_letter_root(mount: &str) -> bool {
    let bytes = mount.as_bytes();
    bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\'
}

/// Discover mounted fixed and removable drive roots using kernel drive metadata
/// (`GetLogicalDrives` + `GetDriveType`) without calling `GetVolumeInformationW`,
/// `GetVolumePathName`, or touching volume storage on the UI thread, so a
/// stalled or transiently unreadable volume never blocks the window thread.
/// Known non-letter folder mounts are kept here and validated off-thread by
/// `probe_mount_space`.
fn discover_mounts(known: &[String]) -> Vec<String> {
    let mask = w::GetLogicalDrives();
    if mask == 0 {
        return known.to_vec();
    }
    let mut mounts = Vec::new();
    for bit in 0..26_u32 {
        if mask & (1 << bit) == 0 {
            continue;
        }
        let letter = (b'A' + bit as u8) as char;
        let mount = format!("{letter}:\\");
        match w::GetDriveType(Some(&mount)) {
            co::DRIVE::FIXED | co::DRIVE::REMOVABLE => mounts.push(mount),
            co::DRIVE::UNKNOWN
                if known
                    .iter()
                    .any(|k| topos::session::mounts_equal(k, &mount)) =>
            {
                mounts.push(mount);
            }
            _ => {}
        }
    }
    for mount in known {
        if !is_drive_letter_root(mount) && !mounts.contains(mount) {
            mounts.push(mount.clone());
        }
    }
    mounts.sort();
    mounts
}

#[derive(PartialEq, Eq)]
enum HoverTarget {
    FreeSpace,
    Node(Vec<usize>),
    Group(Vec<usize>),
}

fn hover_target(tiles: &[treemap::Tile], index: usize) -> Option<HoverTarget> {
    match tiles.get(index)?.kind {
        TileKind::FreeSpace => Some(HoverTarget::FreeSpace),
        TileKind::Group { .. } => Some(HoverTarget::Group(
            treemap::folder_of(tiles, index).unwrap_or_default(),
        )),
        _ => treemap::path_of(tiles, index).map(HoverTarget::Node),
    }
}

/// Whether `curr` arrived within `idle` of `prev`, without letting a backwards
/// jump from a fallback dispatch tick to an earlier queued `MSG.time` falsely
/// merge two separate gestures stalled in the queue.
fn wheel_tick_within_idle(
    prev: WheelTick,
    curr: WheelTick,
    idle: Duration,
    queue_empty_tick: Option<u32>,
) -> bool {
    let (prev_ms, curr_ms) = match (prev, curr) {
        (WheelTick::Queued(a), WheelTick::Queued(b))
        | (WheelTick::Dispatched(a), WheelTick::Dispatched(b))
        | (WheelTick::Queued(a), WheelTick::Dispatched(b)) => (a, b),
        (WheelTick::Dispatched(a), WheelTick::Queued(b)) => {
            let delta = b.wrapping_sub(a);
            if delta >= 0x8000_0000 {
                // `b < a` means packet 2 was already queued before packet 1 was
                // dispatched; treat them as one gesture only when the queue was
                // observed empty of wheel messages within `idle` before `b`
                // (proving `T2 - T1 <= b - empty <= idle`).
                return queue_empty_tick.is_some_and(|empty| {
                    let bound = b.wrapping_sub(empty);
                    bound < 0x8000_0000 && Duration::from_millis(u64::from(bound)) <= idle
                });
            }
            return Duration::from_millis(u64::from(delta)) <= idle;
        }
    };
    let delta_ms = curr_ms.wrapping_sub(prev_ms);
    let gap = if delta_ms >= 0x8000_0000 {
        Duration::ZERO
    } else {
        Duration::from_millis(u64::from(delta_ms))
    };
    gap <= idle
}

/// Convert a logical screen point (from a wheel message in Topos's system-DPI
/// coordinate space) into physical screen pixels matching
/// `DWMWA_EXTENDED_FRAME_BOUNDS` by mapping through the containing monitor's
/// logical and physical rectangles, without resampling the live cursor.
fn logical_to_physical_screen(screen: w::POINT) -> Option<w::POINT> {
    let mon = w::HMONITOR::MonitorFromPoint(screen, co::MONITOR::DEFAULTTONEAREST);
    let mi = mon.GetMonitorInfo().ok()?;
    let log_w = i64::from(mi.rcMonitor.right) - i64::from(mi.rcMonitor.left);
    let log_h = i64::from(mi.rcMonitor.bottom) - i64::from(mi.rcMonitor.top);
    if log_w <= 0 || log_h <= 0 {
        return None;
    }
    let mut dm = w::DEVMODE::default();
    if !w::EnumDisplaySettings(
        Some(&mi.szDevice()),
        w::GmidxEnum::Enum(co::ENUM_SETTINGS::CURRENT),
        &mut dm,
    )
    .ok()?
    {
        return None;
    }
    let phys_w = i64::from(dm.dmPelsWidth);
    let phys_h = i64::from(dm.dmPelsHeight);
    if phys_w <= 0 || phys_h <= 0 {
        return None;
    }
    let pos = dm.dmPosition();
    let dx = (i64::from(screen.x) - i64::from(mi.rcMonitor.left)) * phys_w / log_w;
    let dy = (i64::from(screen.y) - i64::from(mi.rcMonitor.top)) * phys_h / log_h;
    let x = i32::try_from(i64::from(pos.x) + dx).ok()?;
    let y = i32::try_from(i64::from(pos.y) + dy).ok()?;
    Some(w::POINT::with(x, y))
}

/// Whether a visible, non-cloaked, non-click-through disabled top-level window
/// covers Topos at `screen`. `WindowFromPoint` skips disabled windows; we first
/// check `GetDesktopWindow().RealChildWindowFromPoint` as a fast path (if it
/// hits Topos directly, nothing covers `screen`), and otherwise walk top-level
/// windows above Topos in Z-order (so a click-through overlay cannot hide a
/// disabled window beneath it) validating against physical
/// `DWMWA_EXTENDED_FRAME_BOUNDS` at `screen` and any custom window region.
fn covered_by_disabled_window(top: &w::HWND, screen: w::POINT) -> bool {
    if let Some(hit) = w::HWND::GetDesktopWindow().RealChildWindowFromPoint(screen)
        && (hit == *top || top.IsChild(&hit))
    {
        return false;
    }
    let phys_screen = logical_to_physical_screen(screen);
    let mut cur = top.GetWindow(co::GW::HWNDPREV).ok();
    while let Some(hwnd) = cur {
        let ex = hwnd.style_ex();
        let click_through = ex.has(co::WS_EX::LAYERED) && ex.has(co::WS_EX::TRANSPARENT);
        if hwnd.IsWindowVisible()
            && !hwnd.IsIconic()
            && !hwnd.IsWindowEnabled()
            && !click_through
            && !hwnd
                .DwmGetWindowAttribute(co::DWMWA::CLOAKED)
                .is_ok_and(|attr| attr.unwrap_cloaked().raw() != 0)
        {
            let win_rc = hwnd.GetWindowRect().ok();
            let ext_rc = hwnd
                .DwmGetWindowAttribute(co::DWMWA::EXTENDED_FRAME_BOUNDS)
                .ok()
                .and_then(|attr| match attr {
                    w::DwmAttr::ExtendedFrameBounds(rc) => Some(rc),
                    _ => None,
                });
            let in_bounds = match (ext_rc, phys_screen) {
                (Some(rc), Some(pt)) => {
                    pt.x >= rc.left && pt.x < rc.right && pt.y >= rc.top && pt.y < rc.bottom
                }
                _ => win_rc.is_some_and(|rc| {
                    screen.x >= rc.left
                        && screen.x < rc.right
                        && screen.y >= rc.top
                        && screen.y < rc.bottom
                }),
            };
            if in_bounds {
                let in_region = match (win_rc, w::HRGN::CreateRectRgn(w::RECT::default())) {
                    (Some(rc), Ok(rgn)) => match hwnd.GetWindowRgn(&rgn) {
                        Ok(_) => rgn.PtInRegion(screen.x - rc.left, screen.y - rc.top),
                        Err(_) => true,
                    },
                    _ => true,
                };
                if in_region {
                    return true;
                }
            }
        }
        cur = hwnd.GetWindow(co::GW::HWNDPREV).ok();
    }
    false
}

fn map_zoom_hint(session: &Session, ui: &Ui, open: Option<&[usize]>) -> Option<String> {
    let anchor = ui.active_wheel_anchor(session.generation());
    session.zoom_hint_with_anchor(open.unwrap_or(&[]), anchor)
}

/// Paint the map: the cached tiles and captions, then the selection,
/// hover outline, and tooltip over them; or the scan progress before a map
/// exists. Returns whether the hover status hint changed during a rebuild.
fn paint_map(hdc: &w::HDC, hwnd: &w::HWND, session: &Session, ui: &mut Ui) -> w::SysResult<bool> {
    let rc = hwnd.GetClientRect()?;
    let (Ok(width), Ok(height)) = (u32::try_from(rc.right), u32::try_from(rc.bottom)) else {
        return Ok(false);
    };
    if width == 0 || height == 0 {
        ui.map_back_buffer = None;
        return Ok(false);
    }
    let classic = session.settings.classic_font;
    let line = if classic {
        ui.line_classic
    } else {
        ui.line_modern
    };
    let key = session.view_key(width, height, ui.scale(), line);
    let free_total = session.free_space_drive().map(|drive| drive.total_bytes);
    let stale = match (&ui.cache, &key) {
        (Some(cache), Some(key)) => {
            cache.view.key != *key
                || cache.classic_font != classic
                || cache.free_total != free_total
        }
        _ => true,
    };
    let mut hint_changed = false;
    if stale {
        let had_tip = ui.tip.is_some();
        let prev_hover = ui.cache.as_ref().and_then(|cache| {
            let target = ui
                .hover
                .and_then(|index| hover_target(&cache.view.tiles, index))?;
            Some((
                cache.view.key.generation,
                cache.view.key.zoom.clone(),
                target,
            ))
        });
        let prev_hint = ui.hint.clone();
        ui.cache = None;
        ui.hover = None;
        ui.tip = None;
        ui.target = None;
        if ui.mouse.is_some() {
            ui.hint = None;
        }
        if let Some(key) = key
            && let Some((view, frame)) = session.build_view(key)
        {
            let bitmap = gdi::frame_bitmap(hdc, &frame)?;
            drop(frame);
            let font = if classic {
                &ui.fonts.map_classic
            } else {
                &ui.fonts.map_modern
            };
            draw_captions(hdc, &bitmap, &view, font, ui.palette.caption)?;
            if let Some((x, y)) = ui.mouse {
                let hover = treemap::hit(&view.tiles, x as f32, y as f32);
                ui.hover = hover;
                let open = hover.and_then(|index| treemap::folder_of(&view.tiles, index));
                ui.target = open
                    .as_ref()
                    .and_then(|open| treemap::find(&view.tiles, open));
                ui.hint = map_zoom_hint(session, ui, open.as_deref());
                let new_hover = hover
                    .and_then(|index| hover_target(&view.tiles, index))
                    .map(|target| (view.key.generation, view.key.zoom.clone(), target));
                if hover.is_some() {
                    if had_tip && new_hover.is_some() && new_hover == prev_hover {
                        ui.tip = Some((x, y));
                    } else {
                        let _ = hwnd.SetTimer(TIP_TIMER, TIP_DELAY_MS, None);
                    }
                } else {
                    let _ = hwnd.KillTimer(TIP_TIMER);
                }
            }
            ui.cache = Some(MapCache {
                view,
                bitmap,
                classic_font: classic,
                free_total,
            });
        } else if ui.mouse.is_some() {
            let _ = hwnd.KillTimer(TIP_TIMER);
        }
        hint_changed = ui.hint != prev_hint;
    }

    // Take the buffer out while the paint closure reads the rest of Ui.
    let mut buffer = ui.map_back_buffer.take();
    let result = gdi::paint_buffered(hdc, w::SIZE::with(rc.right, rc.bottom), &mut buffer, |dc| {
        let palette = ui.palette;
        let Some(cache) = &ui.cache else {
            gdi::fill(dc, rc, palette.canvas);
            let text = session
                .progress_line()
                .unwrap_or_else(|| session.status().to_owned());
            let _ = dc.SetBkMode(co::BKMODE::TRANSPARENT);
            let _ = dc.SetTextColor(gdi::colorref(palette.caption));
            if let Ok(_font) = dc.SelectObject(&*ui.fonts.ui) {
                gdi::text(
                    dc,
                    &text,
                    rc,
                    co::DT::CENTER | co::DT::VCENTER | co::DT::SINGLELINE | co::DT::END_ELLIPSIS,
                );
            }
            // Before there is a map: a bigger bar under the progress line.
            if let Some(activity) = session.activity() {
                let width = ui.px(320).min(rc.right - ui.px(40));
                let left = (rc.right - width) / 2;
                let top = rc.bottom / 2 + ui.px(14);
                let bar = w::RECT {
                    left,
                    top,
                    right: left + width,
                    bottom: top + ui.px(6),
                };
                gdi::fill(dc, bar, palette.rule);
                paint_progress(dc, bar, ui, activity);
                gdi::outline(dc, bar, 1, palette.border);
            }
            return;
        };
        if let Ok(src) = dc.CreateCompatibleDC()
            && let Ok(_bitmap) = src.SelectObject(&*cache.bitmap)
        {
            let _ = dc.BitBlt(
                w::POINT::default(),
                w::SIZE::with(rc.right, rc.bottom),
                &src,
                w::POINT::default(),
                co::ROP::SRCCOPY,
            );
        }
        let tiles = &cache.view.tiles;
        let zoom = session.zoom();
        let selected = session
            .selected()
            .filter(|path| path.len() > zoom.len() && path.starts_with(zoom))
            .and_then(|path| treemap::find(tiles, &path[zoom.len()..]));
        // The folder a double-click would open, then the selection, then
        // the tile under the pointer, each over the last.
        if let Some(index) = ui.target.filter(|&index| index < tiles.len()) {
            let r = gdi::rect(view::PixelRect::from_rect(tiles[index].rect));
            gdi::outline(dc, r, ui.px(2), palette.link);
        }
        if let Some(index) = selected {
            let r = gdi::rect(view::PixelRect::from_rect(tiles[index].rect));
            gdi::outline(dc, r, ui.px(2), palette.selected);
        }
        if let Some(index) = ui.hover.filter(|&index| index < tiles.len()) {
            let tile = tiles[index];
            let r = gdi::rect(view::PixelRect::from_rect(tile.rect));
            gdi::outline(dc, r, 1, palette.hovered);
            if let Some(at) = ui.tip {
                let (title, body) = match tile.kind {
                    TileKind::Group { folders, largest } => {
                        let folder = treemap::folder_of(tiles, index).unwrap_or_default();
                        session.group_tooltip(&folder, tile.child, tile.bytes, folders, largest)
                    }
                    _ => session.tooltip(treemap::path_of(tiles, index).as_deref()),
                };
                draw_tip(dc, rc, ui, at, &title, &body);
            }
        }
    });
    ui.map_back_buffer = buffer;
    result.map(|()| hint_changed)
}

/// Fill a progress bar's track `bar` for `activity`: the share done from
/// the left, or a segment sweeping across when there is no estimate.
fn paint_progress(dc: &w::HDC, bar: w::RECT, ui: &Ui, activity: Activity) {
    let done = match activity {
        Activity::Scanning { done } => done,
        Activity::Deleting => None,
    };
    let seconds = ui
        .busy_since
        .map_or(0.0, |since| since.elapsed().as_secs_f32());
    let (start, length) = view::progress_span(bar.right - bar.left, done, seconds);
    if length > 0 {
        let fill = w::RECT {
            left: bar.left + start,
            right: bar.left + start + length,
            ..bar
        };
        gdi::fill(dc, fill, ui.palette.link);
    }
}

/// Draw every caption into the map bitmap. Each line is centred and ends in
/// "…" when it is too wide for its tile, so a cut name always shows it is
/// cut.
fn draw_captions(
    hdc: &w::HDC,
    bitmap: &w::HBITMAP,
    view: &View,
    font: &w::HFONT,
    ink: Rgb,
) -> w::SysResult<()> {
    let dc = hdc.CreateCompatibleDC()?;
    let _bitmap = dc.SelectObject(bitmap)?;
    let _font = dc.SelectObject(font)?;
    dc.SetBkMode(co::BKMODE::TRANSPARENT)?;
    dc.SetTextColor(gdi::colorref(ink))?;
    let line = dc.GetTextMetrics()?.tmHeight.max(1);
    let single = co::DT::SINGLELINE | co::DT::VCENTER | co::DT::END_ELLIPSIS;
    let space = gdi::measure(&dc, "  ").cx;
    for caption in &view.captions {
        let clip = gdi::rect(caption.clip);
        if !caption.centered {
            // A folder strip: its name, then its size when both fit.
            let name_w = gdi::measure(&dc, &caption.text).cx;
            let detail = caption.detail.as_deref().filter(|detail| {
                name_w + space + gdi::measure(&dc, detail).cx <= clip.right - clip.left
            });
            gdi::text(&dc, &caption.text, clip, co::DT::LEFT | single);
            if let Some(detail) = detail {
                let after = w::RECT {
                    left: clip.left + name_w + space,
                    ..clip
                };
                gdi::text(&dc, detail, after, co::DT::LEFT | single);
            }
            continue;
        }
        let lines = caption.text.lines().count();
        let height = i32::try_from(lines).unwrap_or(1).saturating_mul(line);
        let mut top = clip.top + ((clip.bottom - clip.top - height) / 2).max(0);
        for text in caption.text.lines() {
            if top >= clip.bottom {
                break;
            }
            let row = w::RECT {
                top,
                bottom: (top + line).min(clip.bottom),
                ..clip
            };
            gdi::text(&dc, text, row, co::DT::CENTER | single);
            top += line;
        }
    }
    Ok(())
}

/// The hover tooltip: name in bold, details below, near the pointer and
/// kept inside the map.
fn draw_tip(dc: &w::HDC, rc: w::RECT, ui: &Ui, at: (i32, i32), title: &str, body: &str) {
    if title.is_empty() {
        return;
    }
    let pad = ui.px(6);
    let measure = |font: &w::HFONT, text: &str| {
        dc.SelectObject(font)
            .map_or(w::SIZE::default(), |_font| gdi::measure(dc, text))
    };
    let head = measure(&ui.fonts.ui_bold, title);
    let rest = measure(&ui.fonts.ui, body);
    let width = head.cx.max(rest.cx) + 2 * pad;
    let height = head.cy + rest.cy + 2 * pad + ui.px(2);
    let mut x = at.0 + ui.px(14);
    let mut y = at.1 + ui.px(20);
    if x + width > rc.right {
        x = (at.0 - width - ui.px(4)).max(0);
    }
    if y + height > rc.bottom {
        y = (at.1 - height - ui.px(4)).max(0);
    }
    let frame = w::RECT {
        left: x,
        top: y,
        right: x + width,
        bottom: y + height,
    };
    gdi::fill(dc, frame, ui.palette.tip_fill);
    gdi::outline(dc, frame, 1, ui.palette.tip_edge);
    let _ = dc.SetBkMode(co::BKMODE::TRANSPARENT);
    let _ = dc.SetTextColor(gdi::colorref(ui.palette.text));
    let inner = w::RECT {
        left: x + pad,
        top: y + pad,
        right: x + width - pad,
        bottom: y + height - pad,
    };
    if let Ok(_font) = dc.SelectObject(&*ui.fonts.ui_bold) {
        gdi::text(dc, title, inner, co::DT::LEFT | co::DT::TOP);
    }
    if let Ok(_font) = dc.SelectObject(&*ui.fonts.ui) {
        gdi::text(
            dc,
            body,
            w::RECT {
                top: inner.top + head.cy + ui.px(2),
                ..inner
            },
            co::DT::LEFT | co::DT::TOP,
        );
    }
}
