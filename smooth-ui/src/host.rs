use super::*;
#[path = "dpi.rs"]
mod dpi;
#[path = "picture_window.rs"]
mod picture_window;
use smooth_compose::{Backdrop, Gfx, Glass, GlassStyle, parts::Frame, play};
#[path = "transitions.rs"]
mod transitions;
use std::time::Instant;
use std::{cell::RefCell, collections::VecDeque, os::windows::ffi::OsStringExt, time::Duration};
use transitions::{Fold, Sheet, Wheel, paint_logo};
#[cfg(test)]
use view::{H, W};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::{Dwm::*, Gdi::*},
        System::{
            LibraryLoader::GetModuleHandleW,
            WinRT::{Composition::ICompositorDesktopInterop, *},
        },
        UI::{HiDpi::*, Input::KeyboardAndMouse::*, Shell::*, WindowsAndMessaging::*},
    },
    core::{Interface, Result as WinResult, w},
};
pub const FOCUS: u32 = WM_APP + 4;
const INVOKE: u32 = WM_APP + 2;

const LEAVE: u32 = 0x2a3;
const RESIZE_FRAME: usize = 3;
const RESIZE_FRAME_MS: u32 = 16;
type Event = (u32, WPARAM, LPARAM);
thread_local! {static EVENTS:RefCell<VecDeque<Event>>=const{RefCell::new(VecDeque::new())};}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        uia::REQUEST_FOCUS => uia::accept_focus(hwnd, w, l),
        WM_GETOBJECT => uia::get_object(hwnd, w, l),
        // Keyboard context menus target the focused control, never the cursor.
        WM_CONTEXTMENU if l.0 == -1 => {
            EVENTS.with_borrow_mut(|q| q.push_back((WM_CONTEXTMENU, w, l)));
            LRESULT(0)
        }
        WM_KEYDOWN | WM_SYSKEYDOWN
            if w.0 == VK_F10.0 as usize && unsafe { GetKeyState(VK_SHIFT.0 as i32) } < 0 =>
        {
            EVENTS.with_borrow_mut(|q| q.push_back((WM_CONTEXTMENU, w, LPARAM(-1))));
            LRESULT(0)
        }
        WM_DPICHANGED => {
            unsafe { dpi::suggest(hwnd, w, l) };
            LRESULT(0)
        }
        WM_MOVE
        | WM_DISPLAYCHANGE
        | WM_SETTINGCHANGE
        | WM_SIZE
        | WM_EXITSIZEMOVE
        | dpi::REFLOW
        | picture_window::EVENT
        | WM_MOUSEMOVE
        | WM_LBUTTONDOWN
        | WM_LBUTTONUP
        | WM_CAPTURECHANGED
        | WM_CLOSE
        | WM_DROPFILES
        | WM_MOUSEWHEEL
        | WM_KEYDOWN
        | LEAVE
        | FOCUS
        | INVOKE
        | WM_TIMER
        | WM_RBUTTONUP
        | WM_LBUTTONDBLCLK => {
            EVENTS.with_borrow_mut(|q| {
                if msg == WM_MOUSEMOVE && q.back().is_some_and(|e| e.0 == msg) {
                    q.pop_back();
                }
                q.push_back((msg, w, l));
            });
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}

fn dropped(w: WPARAM) -> Vec<PathBuf> {
    unsafe {
        let d = HDROP(w.0 as _);
        let mut paths = vec![];
        for i in 0..DragQueryFileW(d, u32::MAX, None) {
            let n = DragQueryFileW(d, i, None);
            let mut data = vec![0; n as usize + 1];
            let count = DragQueryFileW(d, i, Some(&mut data));
            if count > 0 {
                paths.push(std::ffi::OsString::from_wide(&data[..count as usize]).into());
            }
        }
        DragFinish(d);
        paths
    }
}
fn scaled(r: Rect, s: f32) -> Rect {
    rect(r.x * s, r.y * s, r.w * s, r.h * s)
}
fn keyboard(key: usize, state: &State) -> Option<Action> {
    if state.file_menu.is_some() {
        return (key == 0x1b).then_some(Action::DismissFileMenu);
    }
    if state.encoding_menu.is_some() && key == 0x1b {
        return Some(Action::DismissEncoding);
    }
    if unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0 {
        match key {
            0xbb | 0x6b if state.page != Page::Home => return Some(Action::WindowScale(1)),
            0xbd | 0x6d if state.page != Page::Home => return Some(Action::WindowScale(-1)),
            0x41 => return Some(Action::SelectAll),
            0x46 => return Some(Action::Search),
            0x53 => return Some(Action::Apply),
            0x45 => return Some(Action::Extract),
            0x4b => return Some(Action::Advanced(Page::Commands)),
            0x4e => return Some(Action::Advanced(Page::Create)),
            0xbc => return Some(Action::Advanced(Page::Settings)),
            _ => {}
        }
    }
    Some(match key {
        0x1b if state.page == Page::Home => Action::Home,
        0x1b if state.page == Page::Browse => Action::Home,
        0x1b => Action::Back,
        0x08 => Action::Up,
        0x2e => Action::Delete,
        0x71 => Action::Rename,
        0x21 | 0x25
            if state.page == Page::Viewer
                && matches!(state.e.preview, Some(pinezip::Preview::PdfPage { .. })) =>
        {
            Action::PdfTurn(-1)
        }
        0x22 | 0x27
            if state.page == Page::Viewer
                && matches!(state.e.preview, Some(pinezip::Preview::PdfPage { .. })) =>
        {
            Action::PdfTurn(1)
        }
        0x25 if state.page == Page::Viewer
            && matches!(state.e.preview, Some(pinezip::Preview::Picture { .. })) =>
        {
            Action::Previous
        }
        0x27 if state.page == Page::Viewer
            && matches!(state.e.preview, Some(pinezip::Preview::Picture { .. })) =>
        {
            Action::Next
        }
        0x26 => Action::Scroll(-1),
        0x28 => Action::Scroll(1),
        0x21 => Action::Page(false),
        0x22 => Action::Page(true),
        0x74 if state.doc.is_some() => Action::Check,
        0x4f if unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0 => Action::Open,
        _ => return None,
    })
}
pub fn run() -> WinResult<()> {
    run_window(State::startup, |_, _, _| Ok(()))
}

fn run_window(
    start: impl FnOnce() -> Option<State>,
    mut presented: impl FnMut(HWND, &mut State, &view::Spots) -> WinResult<()>,
) -> WinResult<()> {
    unsafe {
        if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).is_err()
            && SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
                .0
                .is_null()
        {
            return Err(windows::core::Error::from_thread());
        }
        RoInitialize(RO_INIT_SINGLETHREADED)?;
        let _queue = CreateDispatcherQueueController(DispatcherQueueOptions {
            dwSize: size_of::<DispatcherQueueOptions>() as _,
            threadType: DQTYPE_THREAD_CURRENT,
            apartmentType: DQTAT_COM_NONE,
        })?;
        let Some(mut state) = start() else {
            return Ok(());
        };
        std::thread::spawn(|| {
            if let Err(err) = pinezip::export::recover() {
                eprintln!("暂存清理待重试: {err}");
            }
            if let Err(err) = pinezip::recover_reader_profiles() {
                eprintln!("读取器配置清理待重试: {err}");
            }
        });
        let mut size_mode = dpi::WindowSize::for_state(&state);
        let instance = GetModuleHandleW(None)?.into();
        let class = w!("PineZipSmooth");
        let arrow = LoadCursorW(None, IDC_ARROW)?;
        let hand = LoadCursorW(None, IDC_HAND)?;
        let resize_cursor = LoadCursorW(None, IDC_SIZEWE)?;
        let wc = WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: Some(proc),
            lpszClassName: class,
            hInstance: instance,
            hCursor: arrow,
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 {
            return Err(windows::core::Error::from_thread());
        }
        let mut area = RECT::default();
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some((&raw mut area).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )?;
        let aw = area.right - area.left;
        let ah = area.bottom - area.top;

        let mut work_area = area;
        let initial = dpi::Layout::fit(GetDpiForSystem(), area, size_mode);
        let (width, height) = (initial.width, initial.height);
        let mut origin = (area.left + (aw - width) / 2, area.top + (ah - height) / 2);
        if state.prefs.remember_window_geometry
            && let Some([x, y]) = state.prefs.window_pos
        {
            let point = POINT {
                x: x as i32,
                y: y as i32,
            };
            let work = dpi::work_area(MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST))?;
            origin = (
                point
                    .x
                    .clamp(work.left, (work.right - width).max(work.left)),
                point
                    .y
                    .clamp(work.top, (work.bottom - height).max(work.top)),
            );
        }
        let hwnd = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_APPWINDOW | WS_EX_ACCEPTFILES,
            class,
            w!("Pressa"),
            WS_POPUP | WS_SYSMENU | WS_MINIMIZEBOX,
            origin.0,
            origin.1,
            width,
            height,
            None,
            None,
            Some(instance),
            None,
        )?;

        let initial = dpi::refresh(hwnd, &mut work_area, WM_EXITSIZEMOVE, size_mode, None)?
            .unwrap_or(initial);
        let initial = dpi::Layout::from_client(hwnd, initial.scale)?;
        let (width, height) = (initial.width, initial.height);
        let mut s = initial.scale;
        let mut canvas = initial.viewport();
        state.set_viewport(canvas);
        initial.region(hwnd)?;
        let yes = 1i32;
        let live = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_HOSTBACKDROPBRUSH,
            (&raw const yes).cast(),
            4,
        )
        .is_ok();
        let gfx = Gfx::new()?;
        let target = gfx
            .compositor
            .cast::<ICompositorDesktopInterop>()?
            .CreateDesktopWindowTarget(hwnd, true)?;
        let area = (width as f32, height as f32);
        let glass = Glass::new(&gfx, area)?;
        let mut style = GlassStyle::new(
            &gfx,
            if live {
                Backdrop::Live
            } else {
                Backdrop::Solid
            },
            s,
            0.6,
        )?;
        let mut live_sheet = Sheet::new(&gfx)?;
        let mut old_sheet = Sheet::new(&gfx)?;
        let logo = gfx.layer()?;
        let mut fold = Fold::default();
        let mut motion = state.motion();
        let mut scene = None;
        let mut hover = None;
        let mut wheel = None;
        let mut animating = false;
        let mut focus = None;
        let ring = Frame::new(&gfx, area, 2. * s, view::colors(&state).accent)?;
        let frame = Frame::new(&gfx, area, 0., view::colors(&state).glow)?;
        let children = glass.content.Children()?;
        children.InsertAtTop(&old_sheet.root)?;
        children.InsertAtTop(&live_sheet.root)?;
        children.InsertAtTop(&logo.visual)?;
        children.InsertAtTop(&frame.visual)?;
        children.InsertAtTop(&ring.visual)?;
        target.SetRoot(&glass.root)?;
        glass.move_to(
            smooth_compose::Shape {
                rect: rect(0., 0., area.0, area.1),
                radius: 22. * s,
            },
            None,
        )?;
        glass.show()?;

        let mut spots = view::Spots::new();
        let mut pointer = interaction::Pointer::default();
        let mut drag_anchor = None;
        let mut resize_drag: Option<dpi::ResizeDrag> = None;
        let mut resize_frame_pending = false;
        let mut last_resize_frame: Option<Instant> = None;
        let mut normal_origin = None;
        let mut restore_origin = None;
        let mut minimized = false;
        let mut ripple = None;
        let mut dirty = true;
        let mut theme = None;
        let mut first = true;
        // Optional interactive test bootstrap. Process the activation click through
        // the regular event loop before the first UIA focus assertion.
        let mut waiting_for_click = cfg!(test) && std::env::var_os("PINEZIP_QA_ACTIVATE").is_some();
        let mut timer = false;
        let mut column_drag: Option<(usize, f32)> = None;
        let mut image_drag: Option<[f32; 2]> = None;
        let mut picture: Option<picture_window::PictureWindow> = None;
        loop {
            if picture.as_ref().is_some_and(|window| !window.alive()) {
                picture = None;
                state.dismiss_picture_navigation();
            }
            if let Some(request) = state.take_picture()
                && let Some(pinezip::Preview::Picture { pixels, original }) = &state.e.preview
                && let Err(error) = picture_window::PictureWindow::show(
                    &mut picture,
                    hwnd,
                    &gfx,
                    &state,
                    request,
                    pixels,
                    *original,
                )
            {
                picture = None;
                state.e.status = crate::language::localized_format!("无法打开图片预览窗口 · {error}", "Could not open the image preview window · {error}");
                state.sync();
                dirty = true;
            }
            state.update_picture_prefetch(
                picture.as_ref().map(picture_window::PictureWindow::request),
            );
            if dirty {
                let next = state.motion();
                if next.reduced && !motion.reduced {
                    live_sheet.reset(true)?;
                    old_sheet.reset(false)?;
                    wheel = None;
                    if let Some(old) = ripple.take() {
                        children.Remove(&old)?;
                    }
                    if let Some(window) = &picture {
                        window.finish_fade()?;
                    }
                }
                motion = next;
            }
            let delay = motion.content_out();
            let running =
                fold.active() || wheel.is_some() || live_sheet.releasing() || old_sheet.releasing();
            if animating != running {
                animating = running;
                if running {
                    if SetTimer(Some(hwnd), 2, 16, None) == 0 {
                        return Err(windows::core::Error::from_thread());
                    }
                } else {
                    KillTimer(Some(hwnd), 2)?;
                }
            }
            if state.active() != timer {
                timer = state.active();
                if timer {
                    if SetTimer(Some(hwnd), 1, 60, None) == 0 {
                        return Err(windows::core::Error::from_thread());
                    }
                } else {
                    KillTimer(Some(hwnd), 1)?;
                }
            }
            let requested_size = dpi::WindowSize::for_state(&state);
            if size_mode != requested_size {
                if requested_size.expanded && !size_mode.expanded {
                    let mut bounds = RECT::default();
                    GetWindowRect(hwnd, &mut bounds)?;
                    normal_origin = Some(POINT { x: bounds.left, y: bounds.top });
                } else if size_mode.expanded && !requested_size.expanded {
                    restore_origin = normal_origin.take();
                }
                size_mode = requested_size;
                resize_drag = None;
                if std::mem::take(&mut resize_frame_pending) {
                    KillTimer(Some(hwnd), RESIZE_FRAME)?;
                }
                wheel = None;
                EVENTS.with_borrow_mut(|q| q.push_front((WM_EXITSIZEMOVE, WPARAM(0), LPARAM(0))));
                dirty = false;
            }
            if dirty {
                let c = view::colors(&state);
                crate::input::set_appearance(c, state.prefs.font_scale);
                let tint = (
                    state.dark,
                    state.prefs.accent_override,
                    state.prefs.surface_override,
                    state.prefs.follow_system_accent,
                    state.prefs.color_mode,
                    state.prefs.font_scale,
                    state.prefs.english_ui,
                );
                if theme != Some(tint) {
                    if let Some(window) = &picture
                        && let Err(error) = window.paint(&state)
                    {
                        state.message = crate::language::localized_format!("图片预览主题更新失败 · {error}", "Could not update the image preview theme · {error}");
                    }
                    glass.style(&style, &c)?;
                    ring.color(&gfx, c.accent)?;
                    frame.color(&gfx, c.text.alpha(0.145))?;
                    theme = Some(tint);
                }
                let key = (
                    state.page,
                    state.page == Page::Browse && state.inspector_visible(),
                );
                if let Some((page, inspector)) = scene.replace(key).filter(|old| *old != key)
                    && !motion.reduced
                {
                    let backwards = state.page == Page::Home
                        || matches!(page, Page::Settings | Page::Viewer)
                        || (inspector && !key.1);
                    std::mem::swap(&mut live_sheet, &mut old_sheet);
                    children.Remove(&live_sheet.root)?;
                    children.InsertAbove(&live_sheet.root, &old_sheet.root)?;
                    let now = Instant::now();
                    old_sheet.transition(false, backwards, s, motion, now)?;
                    live_sheet.reset_press()?;
                    live_sheet.transition(true, backwards, s, motion, now)?;
                }
                let mut nodes = vec![];
                let draw = |p: &mut smooth_compose::Painter| {
                    (spots, nodes) = view::content(p, &state, s);
                    view::paint_toolbar_tip(p, &state, &spots, hover);
                };
                if resize_drag.is_some() {
                    live_sheet.layer.paint_resizing(canvas.0, canvas.1, s, draw)?;
                } else {
                    live_sheet.layer.paint(canvas.0, canvas.1, s, draw)?;
                }
                paint_logo(&logo, &state, s, &mut fold, motion)?;
                if let Some((r, _)) =
                    hover.and_then(|(x, y)| spots.iter().find(|(r, _)| r.contains(x, y)))
                {
                    frame.go(scaled(*r, s), 11. * s, motion.follow(), delay)?;
                } else {
                    frame.hide(delay)?;
                }
                uia::update(hwnd, nodes);
                if uia::has_pending_focus(hwnd) {
                    // Preserve in-flight external UIA SetFocus until FOCUS is processed.
                } else if let Some(idx) =
                    focus.and_then(|a| spots.iter().position(|spot| spot.1 == a))
                {
                    ring.go(scaled(spots[idx].0, s), 11. * s, motion.follow(), delay)?;
                    uia::focus(hwnd, Some(idx));
                } else {
                    focus = None;
                    ring.hide(delay)?;
                }
                // Keep GPU resources reusable between live resize frames.
                if resize_drag.is_none() {
                    gfx.trim();
                }
                dirty = false;
                if first {
                    let _ = ShowWindow(hwnd, SW_SHOW);
                    smooth_compose::glass::fade(
                        &live_sheet.root,
                        Some(0.),
                        1.,
                        motion.startup(),
                        Duration::ZERO,
                    )?;
                    first = false;
                }
                if !waiting_for_click {
                    presented(hwnd, &mut state, &spots)?;
                }
            }
            let Some((msg, w, l)) = EVENTS.with_borrow_mut(|q| q.pop_front()) else {
                let mut m = MSG::default();
                match GetMessageW(&mut m, None, 0, 0).0 {
                    -1 => return Err(windows::core::Error::from_thread()),
                    0 => break,
                    _ => {}
                }
                let _ = TranslateMessage(&m);
                DispatchMessageW(&m);
                continue;
            };
            let x = l.0 as i16 as f32 / s;
            let y = (l.0 >> 16) as i16 as f32 / s;
            let hit = spots.iter().copied().find(|(r, _)| r.contains(x, y));
            let corner = (!size_mode.expanded).then(|| dpi::Corner::hit(x, y, canvas)).flatten();
            // Like the detached picture window, coalesce pointer updates into
            // one frame and use the newest cursor position at render time.
            if resize_drag.is_some() && msg == WM_MOUSEMOVE && GetCapture() == hwnd {
                let interval = Duration::from_millis(u64::from(RESIZE_FRAME_MS));
                let due = last_resize_frame.is_none_or(|last| last.elapsed() >= interval);
                if due {
                    // WM_TIMER is low-priority; a continuous mouse stream must
                    // still render once the frame budget allows it.
                    if std::mem::take(&mut resize_frame_pending) {
                        KillTimer(Some(hwnd), RESIZE_FRAME)?;
                    }
                } else {
                    if !resize_frame_pending {
                        let wait = last_resize_frame
                            .map(|last| interval.saturating_sub(last.elapsed()))
                            .unwrap_or_default();
                        let millis = wait.as_millis().max(1) as u32;
                        resize_frame_pending =
                            SetTimer(Some(hwnd), RESIZE_FRAME, millis, None) != 0;
                    }
                    if resize_frame_pending {
                        continue;
                    }
                    // Fall back to immediate resize if a timer cannot be allocated.
                }
            }
            let resize_tick = msg == WM_TIMER && w.0 == RESIZE_FRAME;
            if resize_tick {
                if !std::mem::take(&mut resize_frame_pending) {
                    continue;
                }
                KillTimer(Some(hwnd), RESIZE_FRAME)?;
            }
            if msg == WM_LBUTTONUP && resize_drag.is_some() && resize_frame_pending {
                // Flush the final pending bounds before persisting them.
                EVENTS.with_borrow_mut(|q| {
                    q.push_front((msg, w, l));
                    q.push_front((WM_TIMER, WPARAM(RESIZE_FRAME), LPARAM(0)));
                });
                continue;
            }
            let resized = if let Some(drag) = &resize_drag
                && (msg == WM_MOUSEMOVE || resize_tick)
                && GetCapture() == hwnd
            {
                last_resize_frame = Some(Instant::now());
                Some(drag.update(hwnd, work_area, size_mode, s)?)
            } else {
                None
            };
            let divider = hit.and_then(|(r, a)| {
                if let Action::Sort(col) = a
                    && r.right() - x <= 7.
                {
                    app::SORTS
                        .iter()
                        .position(|(c, _)| *c == col)
                        .map(|i| (i, r.x))
                } else {
                    None
                }
            });
            if matches!(
                msg,
                WM_LBUTTONDOWN
                    | WM_RBUTTONUP
                    | WM_LBUTTONDBLCLK
                    | WM_KEYDOWN
                    | WM_DROPFILES
                    | INVOKE
                    | FOCUS
                    | WM_CONTEXTMENU
            ) {
                wheel = None;
            }
            let action = match msg {
                WM_SIZE if w.0 as u32 == SIZE_MINIMIZED => {
                    minimized = true;
                    continue;
                }
                // Ignore WM_SIZE generated by our own DPI resize.
                WM_SIZE if !std::mem::take(&mut minimized) => continue,
                _ if resized.is_some()
                    || matches!(
                        msg,
                        WM_MOVE
                            | WM_DISPLAYCHANGE
                            | WM_SETTINGCHANGE
                            | WM_SIZE
                            | WM_EXITSIZEMOVE
                            | dpi::REFLOW
                    ) =>
                {
                    if msg == WM_SETTINGCHANGE {
                        state.set_preferences();
                        theme = None;
                        dirty = true;
                    }
                    let recovered = msg == WM_DISPLAYCHANGE && gfx.recover();
                    if recovered
                        && let Some(window) = &mut picture
                        && let Err(error) = window.paint(&state)
                    {
                        state.e.status = crate::language::localized_format!("无法重绘图片预览窗口 · {error}", "Could not redraw the image preview window · {error}");
                        state.sync();
                        dirty = true;
                    }
                    let layout = if resized.is_some() {
                        resized
                    } else {
                        dpi::refresh(
                            hwnd,
                            &mut work_area,
                            msg,
                            size_mode,
                            if msg == WM_EXITSIZEMOVE { restore_origin.take() } else { None },
                        )?
                    };
                    let Some(layout) = layout else {
                        continue;
                    };
                    let layout = dpi::Layout::from_client(hwnd, layout.scale)?;
                    let viewport = layout.viewport();
                    if layout.scale != s
                        || viewport != canvas
                        || recovered
                        || msg == WM_EXITSIZEMOVE
                        || msg == WM_SETTINGCHANGE
                    {
                        let scale_changed = s != layout.scale;
                        s = layout.scale;
                        canvas = viewport;
                        state.set_viewport(canvas);
                        wheel = None;
                        layout.region(hwnd)?;
                        let area = (layout.width as f32, layout.height as f32);
                        glass.resize_overlay(area.0, area.1)?;
                        glass.move_to(
                            smooth_compose::Shape {
                                rect: rect(0., 0., area.0, area.1),
                                radius: 22. * s,
                            },
                            None,
                        )?;
                        if scale_changed || recovered {
                            style = GlassStyle::new(
                                &gfx,
                                if live { Backdrop::Live } else { Backdrop::Solid },
                                s,
                                0.6,
                            )?;
                            theme = None;
                        }
                        if recovered {
                            live_sheet.reset(true)?;
                            old_sheet.reset(false)?;
                        }
                        ring.resize(area, 2. * s)?;
                        frame.resize(area, 0.)?;
                        if hover.is_some() {
                            let mut pt = POINT::default();
                            GetCursorPos(&mut pt)?;
                            ScreenToClient(hwnd, &mut pt).ok()?;
                            hover = Some((pt.x as f32 / s, pt.y as f32 / s));
                        }
                        dirty = true;
                    }
                    continue;
                }
                WM_TIMER if w.0 == 2 => {
                    let now = Instant::now();
                    live_sheet.tick(now)?;
                    old_sheet.tick(now)?;
                    if fold.active() {
                        paint_logo(&logo, &state, s, &mut fold, motion)?;
                    }
                    dirty |= Wheel::tick(&mut wheel, &mut state, now);
                    continue;
                }
                WM_TIMER => {
                    dirty = state.tick();
                    if state.e.exit_requested && state.e.close() {
                        break;
                    }
                    continue;
                }
                picture_window::EVENT => {
                    if let Some(window) = &mut picture {
                        if let Err(error) = window.interact(w.0, &mut state) {
                            state.e.status = crate::language::localized_format!("图片预览操作失败 · {error}", "Image preview action failed · {error}");
                        }
                        state.sync();
                        dirty = true;
                    }
                    continue;
                }
                WM_RBUTTONUP | WM_CONTEXTMENU if state.file_menu.is_some() => {
                    Some(Action::DismissFileMenu)
                }
                WM_RBUTTONUP if state.encoding_menu.is_some() => Some(Action::DismissEncoding),
                WM_RBUTTONUP if interaction::on_sidebar(&state, x, y) => {
                    let mut pt = POINT {
                        x: l.0 as i16 as i32,
                        y: (l.0 >> 16) as i16 as i32,
                    };
                    ClientToScreen(hwnd, &mut pt).ok()?;
                    interaction::select_panel(hwnd, &state, pt.x, pt.y)?
                }
                WM_CONTEXTMENU | WM_RBUTTONUP if state.encoding_menu.is_none() => {
                    let anchor = if msg == WM_CONTEXTMENU {
                        let source = focus.or_else(|| state.focused.map(Action::Row));
                        spots
                            .iter()
                            .copied()
                            .find(|(_, action)| Some(*action) == source)
                    } else {
                        hit
                    };
                    if let Some((r, source)) = anchor {
                        let point = if msg == WM_CONTEXTMENU {
                            (r.x + 14., r.bottom())
                        } else {
                            (x, y)
                        };
                        if state.open_file_menu(Some(source), point) {
                            focus = Some(Action::FileMenuChoice(0));
                            dirty = true;
                        }
                    }
                    None
                }
                WM_LBUTTONDBLCLK => state.double_click(hit.map(|(_, a)| a), y),
                WM_MOUSEMOVE => {
                    if let Some((i, left)) = column_drag {
                        state.resize_column(i, x - left);
                        dirty = true;
                        continue;
                    }
                    if let Some([lx, ly]) = image_drag {
                        state.pan_image([x - lx, y - ly]);
                        dirty = true;
                        continue;
                    }
                    if GetCapture() == hwnd
                        && let Some(request) = pointer.moving(&state, x, y, w.0 & 8 != 0)
                    {
                        ReleaseCapture()?;
                        state.e.start(request);
                        state.sync();
                        dirty = true;
                        continue;
                    }
                    if let Some(anchor) = drag_anchor {
                        dpi::drag(hwnd, anchor, s)?;
                        continue;
                    }
                    let old_tip = view::toolbar_tip(&state, &spots, hover).map(|(_, text)| text);
                    hover = None;
                    if let Some(corner) = corner {
                        dirty |= old_tip.is_some();
                        SetCursor(Some(LoadCursorW(None, corner.cursor())?));
                        frame.hide(delay)?;
                        continue;
                    }
                    TrackMouseEvent(&mut TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as _,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    })?;
                    if let Some((r, _)) = hit {
                        SetCursor(Some(if divider.is_some() {
                            resize_cursor
                        } else {
                            hand
                        }));
                        hover = Some((x, y));
                        frame.go(scaled(r, s), 11. * s, motion.follow(), delay)?;
                    } else {
                        SetCursor(Some(arrow));
                        frame.hide(delay)?;
                    }
                    let new_tip = view::toolbar_tip(&state, &spots, hover).map(|(_, text)| text);
                    dirty |= old_tip != new_tip;
                    continue;
                }
                LEAVE => {
                    dirty |= view::toolbar_tip(&state, &spots, hover).is_some();
                    hover = None;
                    frame.hide(delay)?;
                    continue;
                }
                WM_LBUTTONDOWN if state.file_menu.is_some() && hit.is_none() => {
                    Some(Action::DismissFileMenu)
                }
                WM_LBUTTONDOWN
                    if state.file_menu.is_none()
                        && let Some(corner) = corner =>
                {
                    resize_drag = Some(corner.begin(hwnd)?);
                    last_resize_frame = None;
                    // Finish pre-existing transitions once, not at every size.
                    live_sheet.reset(true)?;
                    old_sheet.reset(false)?;
                    SetCapture(hwnd);
                    continue;
                }
                WM_LBUTTONDOWN if state.encoding_menu.is_some() && hit.is_none() => {
                    Some(Action::DismissEncoding)
                }
                WM_LBUTTONDOWN if hit.is_none() && interaction::outside_settings(&state, x, y) => {
                    Some(Action::Back)
                }
                WM_LBUTTONDOWN => {
                    focus = None;
                    ring.hide(delay)?;
                    uia::focus(hwnd, None);
                    if divider.is_some() {
                        SetCapture(hwnd);
                        column_drag = divider;
                        continue;
                    }
                    if state.page == Page::Viewer
                        && matches!(state.e.preview, Some(pinezip::Preview::Picture { .. }))
                        && hit.is_none()
                        && y > 120.
                        && y < 676.
                    {
                        SetCapture(hwnd);
                        image_drag = Some([x - state.pan[0], y - state.pan[1]]);
                        continue;
                    }
                    if let Some((r, a)) = hit {
                        SetCapture(hwnd);
                        pointer.down(&state, a, x, y);
                        if motion.reduced {
                            continue;
                        }
                        if !(a == Action::EnterWorkspace
                            || (a == Action::Home && state.page != Page::Home))
                        {
                            live_sheet.down(scaled(r, s), motion)?;
                        }
                        if let Some(old) = ripple.take() {
                            children.Remove(&old)?;
                        }
                        let bloom = play::bloom(
                            &gfx,
                            scaled(r, s),
                            12. * s,
                            (x * s, y * s),
                            view::colors(&state).text.alpha(0.18),
                            motion.bloom(),
                        )?;
                        children.InsertAtTop(&bloom)?;
                        ripple = Some(bloom);
                    } else if y < 68. && !size_mode.expanded {
                        SetCapture(hwnd);
                        drag_anchor = Some((x, y));
                        frame.hide(delay)?;
                    }
                    continue;
                }
                WM_CAPTURECHANGED => {
                    if resize_drag.take().is_some() {
                        if std::mem::take(&mut resize_frame_pending) {
                            KillTimer(Some(hwnd), RESIZE_FRAME)?;
                        }
                        dirty = true;
                        EVENTS.with_borrow_mut(|q| q.push_front((WM_EXITSIZEMOVE, WPARAM(0), LPARAM(0))));
                    }
                    image_drag = None;
                    column_drag = None;
                    pointer = interaction::Pointer::default();
                    drag_anchor = None;
                    live_sheet.press_scale(false, motion)?;
                    old_sheet.press_scale(false, motion)?;
                    continue;
                }
                WM_LBUTTONUP => {
                    if waiting_for_click {
                        assert_eq!(GetForegroundWindow(), hwnd);
                        waiting_for_click = false;
                        dirty = true;
                    }
                    let finished_resize = resize_drag.take().is_some();
                    if finished_resize {
                        // Exact-size repaint after the reused live surface.
                        dirty = true;
                        let size = Some([canvas.0, canvas.1]);
                        if state.page == Page::Home {
                            state.prefs.home_window_size = size;
                        } else {
                            state.prefs.window_size = size;
                            state.prefs.window_maximized = false;
                        }
                        size_mode = dpi::WindowSize::for_state(&state);
                    }
                    if column_drag.take().is_some() {
                        if let Err(err) = state.prefs.save() {
                            state.e.status = err.to_string();
                            state.sync();
                            dirty = true;
                        }
                        ReleaseCapture()?;
                        continue;
                    }
                    if (drag_anchor.is_some() || finished_resize)
                        && state.prefs.remember_window_geometry
                    {
                        let mut bounds = RECT::default();
                        GetWindowRect(hwnd, &mut bounds)?;
                        state.prefs.window_pos = Some([bounds.left as f32, bounds.top as f32]);
                        if let Err(err) = state.prefs.save() {
                            state.e.status = err.to_string();
                            state.sync();
                            dirty = true;
                        }
                    }
                    if finished_resize
                        || image_drag.take().is_some()
                        || drag_anchor.take().is_some()
                    {
                        if GetCapture() == hwnd {
                            ReleaseCapture()?;
                        }
                        continue;
                    }
                    if GetCapture() != hwnd {
                        pointer = interaction::Pointer::default();
                        continue;
                    }
                    live_sheet.press_scale(false, motion)?;
                    let release = pointer.release(&state, hit.map(|(_, action)| action));
                    ReleaseCapture()?;
                    if let Some(release) = release {
                        dirty = true;
                        release.dispatch(&mut state, || {
                            rfd::FileDialog::new()
                                .set_title(crate::language::tr("选择提取目录"))
                                .pick_folder()
                        })
                    } else {
                        None
                    }
                }
                WM_DROPFILES => {
                    state.file_menu = None;
                    dirty = true;
                    let paths = dropped(w);
                    if !state.busy {
                        state.dropped(paths);
                        dirty = true;
                    }
                    continue;
                }
                WM_MOUSEWHEEL if state.file_menu.is_some() => None,
                WM_MOUSEWHEEL => {
                    let mut pt = POINT {
                        x: l.0 as i16 as i32,
                        y: (l.0 >> 16) as i16 as i32,
                    };
                    let _ = ScreenToClient(hwnd, &mut pt);
                    let (px, py) = (pt.x as f32 / s, pt.y as f32 / s);
                    let step = if ((w.0 >> 16) as i16) < 0 { 1 } else { -1 };
                    if state.page == Page::Browse
                        && !state.grid
                        && GetKeyState(VK_SHIFT.0 as i32) < 0
                    {
                        Some(Action::ColumnScroll(step > 0))
                    } else if interaction::on_sidebar(&state, px, py)
                    {
                        state.tree_offset = state
                            .tree_offset
                            .saturating_add_signed(step as isize)
                            .min(state.e.tree.nodes().len().saturating_sub(view::tree_capacity(&state)));
                        dirty = true;
                        continue;
                    } else if state.page == Page::Viewer
                        && matches!(state.e.preview, Some(pinezip::Preview::Picture { .. }))
                    {
                        Some(Action::Zoom(-step))
                    } else if state.page == Page::Browse
                        && view::browser_layout(&state).inspector.is_some_and(|r| r.contains(px, py))
                    {
                        Some(Action::PreviewScroll(step * 3))
                    } else {
                        if state.page == Page::Browse && !motion.reduced && GetCapture() != hwnd {
                            Wheel::push(&mut wheel, &mut state, step, motion);
                            dirty = true;
                            continue;
                        }
                        Some(Action::Scroll(step * 3))
                    }
                }
                FOCUS | WM_KEYDOWN
                    if msg == FOCUS
                        || w.0 == 9
                        || ((state.encoding_menu.is_some() || state.file_menu.is_some())
                            && matches!(w.0, 0x26 | 0x28)) =>
                {
                    let len = spots.len();
                    if len == 0 {
                        continue;
                    }
                    let idx = if msg == FOCUS {
                        let Some(target) = uia::take_pending_focus(hwnd, w) else {
                            continue;
                        };
                        let Some(idx) = target else {
                            focus = None;
                            ring.hide(delay)?;
                            uia::notify_request(hwnd);
                            continue;
                        };
                        idx
                    } else {
                        let arrows = matches!(w.0, 0x26 | 0x28);
                        let len = if arrows && state.encoding_menu.is_some() {
                            pinezip::MODES.len()
                        } else {
                            len
                        };
                        let back = w.0 == 0x26 || (!arrows && GetKeyState(VK_SHIFT.0 as i32) < 0);
                        let current =
                            focus.and_then(|a| spots.iter().take(len).position(|spot| spot.1 == a));
                        match (current, back) {
                            (None, false) => 0,
                            (None, true) => len - 1,
                            (Some(i), false) => (i + 1) % len,
                            (Some(i), true) => (i + len - 1) % len,
                        }
                    };
                    focus = Some(spots[idx].1);
                    ring.go(scaled(spots[idx].0, s), 11. * s, motion.follow(), delay)?;
                    if msg == FOCUS {
                        // Notification can synchronously trigger a newer SetFocus.
                        // Don't overwrite the newer request with this accepted index.
                        uia::notify_request(hwnd);
                    } else {
                        uia::focus(hwnd, Some(idx));
                    }
                    continue;
                }
                WM_KEYDOWN if matches!(w.0, 13 | 32) => focus,
                WM_KEYDOWN => keyboard(w.0, &state),
                INVOKE if uia::valid(hwnd, w, l) => {
                    #[cfg(test)]
                    assert_eq!(uia::focused_control(hwnd), Some(w.0));
                    spots.get(w.0).map(|spot| spot.1)
                }
                WM_CLOSE => Some(Action::Close),
                _ => None,
            };
            if let Some(a) = action {
                if a == Action::EnterWorkspace || (a == Action::Home && state.page != Page::Home) {
                    fold.click(motion);
                }
                let was_encoding = state.encoding_menu.is_some();
                let file_menu_source = state.file_menu.as_ref().map(|menu| menu.source);
                match a {
                    Action::Close => {
                        if state.e.close() {
                            break;
                        }
                    }
                    Action::Min => {
                        let _ = ShowWindow(hwnd, SW_MINIMIZE);
                    }
                    _ => state.act(
                        a,
                        GetKeyState(VK_CONTROL.0 as i32) < 0,
                        GetKeyState(VK_SHIFT.0 as i32) < 0,
                    ),
                }
                if let Some(menu) = state.encoding_menu
                    && !was_encoding
                {
                    focus = Some(Action::ChooseEncoding(menu.selected));
                } else if was_encoding && state.encoding_menu.is_none() {
                    focus = (state.page == Page::Browse).then_some(Action::Encoding);
                } else if matches!(a, Action::DismissFileMenu) {
                    focus = file_menu_source;
                }
                state.sync();
                dirty = true;
            }
        }
        uia::disconnect(hwnd);
        DestroyWindow(hwnd)?;
    }
    Ok(())
}
#[test]
#[ignore = "requires an interactive Windows desktop and the reader executable"]
fn smooth_window_ui_automation() -> anyhow::Result<()> {
    use Action::{Advanced, Back, Close, Metadata, Option as Field};
    use Page::*;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("真实窗口.zip");
    std::fs::write(
        &path,
        crate::tests::sample(&[("目录/示例.txt", "原生预览".as_bytes())])?,
    )?;
    let input = dir.path().join("来源.txt");
    std::fs::write(&input, "往返测试")?;
    let output = dir.path().join("新建.zip");
    let mut submitted = 0;
    let mut steps = VecDeque::from([
        (Home, Action::HomeRow(0)),
        (Home, Action::PreviewSelected),
        (Browse, Metadata(true)),
        (Browse, Metadata(true)),
        (Browse, Action::Checksum),
        (Browse, Metadata(false)),
        (Browse, Advanced(Viewer)),
        (Viewer, Back),
        (Browse, Action::WindowScale(0)),
        (Browse, Action::WindowScale(0)),
        (Browse, Action::ColumnScroll(true)),
        (Browse, Action::ColumnScroll(false)),
        (Browse, Action::Grid),
        (Browse, Action::Grid),
        (Browse, Action::ExtractSelected),
        (Extract, Action::Submit),
        (Tasks, Back),
        (Browse, Action::Extract),
        (Extract, Action::Submit),
        (Tasks, Back),
        (Browse, Advanced(Create)),
        (Create, Action::Submit),
        (Tasks, Back),
        (Browse, Advanced(Edit)),
        (Edit, Back),
        (Browse, Advanced(Commands)),
        (Commands, Back),
        (Browse, Action::Check),
        (Browse, Advanced(Tasks)),
        (Tasks, Advanced(Tools)),
    ]);
    for i in [0, 1, 2, 5, 6] {
        steps.extend([(Tools, Field(i)), (Tools, Advanced(Tools))]);
    }
    steps.push_back((Tools, Advanced(Settings)));
    for i in 1..=9 {
        steps.extend([(Settings, Field(i)), (Settings, Advanced(Settings))]);
    }
    steps.extend([(Settings, Action::Home), (Home, Close)]);
    let mut last = None;
    let started = std::time::Instant::now();
    run_window(
        || {
            let mut state = State::default();
            state.prefs.record_recent = false;
            state.prefs.reduced_motion = true;
            state.prefs.remember_window_geometry = false;
            state.e.open(path);
            state.sync();
            Some(state)
        },
        |hwnd, state, spots| {
            assert!(started.elapsed() < Duration::from_secs(45));
            if state.e.busy() || steps.is_empty() {
                return Ok(());
            }
            let (page, action) = steps.pop_front().unwrap();
            assert_eq!(page, state.page, "after {last:?}");
            match last {
                Some(Action::HomeRow(0)) => {
                    assert!(state.selected.contains(&0) && state.e.preview.is_none());
                }
                Some(Action::PreviewSelected) => {
                    assert!(
                        matches!(state.e.preview,Some(pinezip::Preview::Text(ref text)) if text=="原生预览")
                    );
                    assert!(state.selected.contains(&0));
                }
                Some(Action::Submit) => {
                    assert_eq!(
                        state.e.task_state,
                        worker::TaskState::Succeeded,
                        "{}",
                        state.e.status
                    );
                    submitted += 1;
                }
                Some(Action::WindowScale(_)) => {
                    let mut bounds = RECT::default();
                    unsafe {
                        GetWindowRect(hwnd, &mut bounds)?;
                        let work =
                            dpi::work_area(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST))?;
                        let expected = dpi::Layout::fit(GetDpiForWindow(hwnd), work, dpi::WindowSize::for_state(state));
                        assert_eq!(
                            (bounds.right - bounds.left, bounds.bottom - bounds.top),
                            (expected.width, expected.height)
                        );
                    }
                }
                Some(Action::Checksum) => {
                    let hash = state.e.checksum.as_ref().unwrap();
                    assert_eq!(hash.index, 0);
                    assert!(state.metadata().contains(&hash.sha256));
                    for which in [true, false] {
                        assert!(spots.iter().any(|(_, a)| *a == Action::CopyHash(which)));
                    }
                }
                Some(Metadata(value)) => assert_eq!(value, state.meta),
                Some(Action::ColumnScroll(forward)) => assert_eq!(state.horizontal > 0, forward),
                Some(Action::Check) => assert_eq!(state.e.task_state, worker::TaskState::Succeeded),
                Some(Field(_)) => assert!(!state.fields().is_empty()),
                _ => {}
            }
            if action == Action::Submit {
                if page == Page::Create {
                    state.forms.add_inputs(vec![input.clone()]);
                    state.forms.set_test_output(pinezip::Format::Zip, &output);
                } else {
                    let dest = dir.path().join(format!("解压{submitted}"));
                    std::fs::create_dir(&dest).unwrap();
                    state.forms.set_test_destination(&dest);
                }
            }
            let index = spots
                .iter()
                .position(|(_, a)| *a == action)
                .unwrap_or_else(|| panic!("missing {action:?} on {page:?}: {}", state.e.status));
            let label = uia::invoke_control(hwnd, index)?;
            println!("{page:?} -> {label}");
            last = Some(action);
            Ok(())
        },
    )?;
    assert!(steps.is_empty());
    assert_eq!(submitted, 3);
    for i in 0..2 {
        let mut folder = dir.path().join(format!("解压{i}"));
        while folder.is_dir() {
            let entries = std::fs::read_dir(folder)?.collect::<std::io::Result<Vec<_>>>()?;
            assert_eq!(entries.len(), 1);
            folder = entries[0].path();
        }
        assert_eq!(std::fs::read_to_string(folder)?, "原生预览");
    }
    let mut archive = pinezip::Archive::open(&output, "auto")?;
    assert_eq!(archive.preview(0)?, "往返测试".as_bytes());
    Ok(())
}

#[cfg(test)]
pub(crate) fn native_paint(
    check: impl FnOnce(&std::rc::Rc<Gfx>) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    unsafe {
        RoInitialize(RO_INIT_SINGLETHREADED)?;
        let _queue = CreateDispatcherQueueController(DispatcherQueueOptions {
            dwSize: size_of::<DispatcherQueueOptions>() as _,
            threadType: DQTYPE_THREAD_CURRENT,
            apartmentType: DQTAT_COM_NONE,
        })?;
        check(&Gfx::new()?)
    }
}
#[test]
#[ignore = "Windows compositor"]
fn e2e_settings_panel_all_categories_modes_dpi_and_sizes() -> anyhow::Result<()> {
    use crate::themes::ColorMode;
    native_paint(|gfx| {
        let layer = gfx.layer()?;
        let mut state = State::default();
        state.act(Action::Advanced(Page::Settings), false, false);
        let (w, h) = view::DESK;
        let draw = |state: &State, scale: f32| -> WinResult<()> {
            layer.paint(w, h, scale, |p| {
                let (spots, nodes) = view::draw(p, state, scale);
                assert!(spots.len() > 8);
                for (i, (r, _)) in spots.iter().enumerate() {
                    assert!(r.x >= 0. && r.y >= 0. && r.right() <= w && r.bottom() <= h);
                    let n = nodes.iter().find(|n| n.index == Some(i)).unwrap();
                    assert!(!n.name.is_empty());
                    assert_eq!(n.rect.left, (r.x * scale).round() as i32);
                    assert_eq!(n.rect.bottom, (r.bottom() * scale).round() as i32);
                }
            })?;
            Ok(())
        };
        for i in 1..=9 {
            state.act(Action::Option(i), false, false);
            assert_eq!(state.fields()[0].0, crate::language::tr("返回设置"));
            draw(&state, 1.)?;
            state.act(Action::Option(0), false, false);
        }
        for mode in [
            ColorMode::Light,
            ColorMode::Dark,
            ColorMode::HighContrast,
            ColorMode::System,
        ] {
            state.prefs.color_mode = mode;
            state.set_preferences();
            for dpi in [96, 120, 144, 192] {
                for (right, bottom) in [(560, 420), (1280, 800), (3840, 2160)] {
                    let fit = dpi::Layout::fit(
                        dpi,
                        RECT {
                            right,
                            bottom,
                            ..Default::default()
                        },
                        dpi::WindowSize::for_state(&state),
                    );
                    assert!(fit.width <= right && fit.height <= bottom);
                    draw(&state, fit.scale)?;
                }
            }
        }
        Ok(())
    })
}

#[test]
#[ignore = "Windows compositor"]
fn e2e_scale_10000_entries_tree_and_virtualized_render() -> anyhow::Result<()> {
    use crate::tree;
    use pinezip::Format;
    use std::time::Instant;
    let mut entries = Vec::with_capacity(10_000);
    for i in 0..10_000 {
        let name = format!("dir_{:02}/sub_{:02}/file_{i:05}.txt", i % 20, i % 50);
        entries.push(pinezip::Entry {
            raw_name: name.as_bytes().to_vec().into_boxed_slice(),
            name,
            size: (i as u64) * 17,
            dir: false,
            enc: "utf-8",
            crc: i as u32,
            zip_method: Some(8),
        });
    }
    let entries_arc: std::sync::Arc<[pinezip::Entry]> = entries.into();
    let start_build = Instant::now();
    let tree = std::sync::Arc::new(tree::ArchiveTree::build(
        entries_arc.clone(),
        None,
        Format::Zip,
    ));
    let build_ms = start_build.elapsed().as_millis();
    assert!(build_ms < 1000, "10k tree build took {build_ms}ms");
    native_paint(|gfx| {
        let mut state = State::default();
        state.prefs.record_recent = false;
        state.page = Page::Browse;
        state.e.tree = tree;
        state.e.list = entries_arc.clone();
        state.e.format = Some(Format::Zip);
        state.e.revision += 1;
        state.sync();
        state.filter.search_all = true;
        state.filter.query = "file_".into();
        state.rebuild();
        assert_eq!(state.rows.len(), 10000);
        let mut wheel = None;
        let motion = smooth_motion::Motion::default();
        for grid in [true, false] {
            state.grid = grid;
            state.offset = 0;
            let step = state.row_stride();
            Wheel::push(&mut wheel, &mut state, 1, motion);
            assert_eq!(state.offset, step);
            Wheel::push(&mut wheel, &mut state, 1, motion);
            assert!(Wheel::tick(
                &mut wheel,
                &mut state,
                Instant::now() + Duration::from_secs(1)
            ));
            assert_eq!(state.offset, 6 * step);
            Wheel::push(&mut wheel, &mut state, 1, motion);
            Wheel::push(&mut wheel, &mut state, -1, motion);
            assert!(Wheel::tick(
                &mut wheel,
                &mut state,
                Instant::now() + Duration::from_secs(1)
            ));
            assert_eq!(state.offset, 4 * step);
            state.offset = 0;
            Wheel::push(&mut wheel, &mut state, -1, motion);
            assert!(wheel.is_none());
        }
        let layer = gfx.layer()?;
        let start_draw = Instant::now();
        for i in 0..5 {
            state.offset = i * 2000;
            layer.paint(view::DESK.0, view::DESK.1, 1., |p| {
                let (spots, nodes) = view::draw(p, &state, 1.);
                assert_eq!(
                    spots
                        .iter()
                        .filter(|(_, a)| matches!(a, Action::Row(_)))
                        .count(),
                    state.capacity()
                );
                assert!(nodes.len() < 256);
            })?;
        }
        let draw_ms = start_draw.elapsed().as_millis();
        assert!(draw_ms < 2000, "5 virtualized frames took {draw_ms}ms");
        println!("10k tree {build_ms}ms; 5 frames {draw_ms}ms");
        Ok(())
    })
}
