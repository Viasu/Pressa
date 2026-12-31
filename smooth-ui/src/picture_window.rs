use crate::{Action, State, app::PictureRequest, rect, view};
use smooth_compose::{Bitmap, Gfx, Layer};
use smooth_shapes::color::Palette;
use std::{
    cell::RefCell,
    rc::{Rc, Weak},
};
use windows::{
    UI::Composition::Desktop::DesktopWindowTarget,
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::{LibraryLoader::GetModuleHandleW, WinRT::Composition::ICompositorDesktopInterop},
        UI::{HiDpi::GetDpiForWindow, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
    core::{HSTRING, Interface, Result, w},
};

pub const EVENT: u32 = WM_APP + 6;
const PREVIOUS: usize = 1;
const NEXT: usize = 2;
const ZOOM_OUT: usize = 3;
const ZOOM_IN: usize = 4;
const RESET: usize = 5;
const COPY: usize = 6;
const REPAINT: usize = 7;
const TOGGLE_IMMERSIVE: usize = 8;
const FULLSCREEN: usize = 9;
const HIDE_TOP: usize = 10;
const HIDE_BOTTOM: usize = 11;
const LIVE_FRAME: usize = 12;
const LEAVE: u32 = 0x2a3;

// Windows runs its own message loop during native resizing. Repaint the single
// preview there, without waiting for the main window's event queue.
thread_local! {
    static PREVIEW: RefCell<Weak<RefCell<Canvas>>> = const { RefCell::new(Weak::new()) };
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        let main = HWND(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as _);
        let command = match msg {
            WM_NCCALCSIZE => return LRESULT(0),
            WM_NCHITTEST => {
                if in_fullscreen(hwnd) {
                    return LRESULT(HTCLIENT as isize);
                }
                let mut bounds = RECT::default();
                if GetWindowRect(hwnd, &mut bounds).is_ok() {
                    let scale = GetDpiForWindow(hwnd).max(96) as f32 / 96.;
                    let x = (l.0 as i16 as i32 - bounds.left) as f32 / scale;
                    let y = ((l.0 >> 16) as i16 as i32 - bounds.top) as f32 / scale;
                    let right = (bounds.right - bounds.left) as f32 / scale - x;
                    let bottom = (bounds.bottom - bounds.top) as f32 / scale - y;
                    let hit = if x < 14. && y < 14. {
                        HTTOPLEFT
                    } else if right < 14. && y < 14. {
                        HTTOPRIGHT
                    } else if x < 14. && bottom < 14. {
                        HTBOTTOMLEFT
                    } else if right < 14. && bottom < 14. {
                        HTBOTTOMRIGHT
                    } else if x < 5. {
                        HTLEFT
                    } else if right < 5. {
                        HTRIGHT
                    } else if y < 5. {
                        HTTOP
                    } else if bottom < 5. {
                        HTBOTTOM
                    } else if y < 60. && right > 134. && !is_immersive(hwnd) {
                        HTCAPTION
                    } else {
                        HTCLIENT
                    };
                    return LRESULT(hit as isize);
                }
                None
            }
            WM_GETMINMAXINFO => {
                let limits = &mut *(l.0 as *mut MINMAXINFO);
                let dpi = GetDpiForWindow(hwnd).max(96) as i32;
                limits.ptMinTrackSize = POINT {
                    x: 340 * dpi / 96,
                    y: 220 * dpi / 96,
                };
                return LRESULT(0);
            }
            WM_ENTERSIZEMOVE | WM_EXITSIZEMOVE => {
                if let Some(canvas) = PREVIEW.with_borrow(Weak::upgrade)
                    && let Ok(mut canvas) = canvas.try_borrow_mut()
                    && canvas.hwnd == hwnd
                {
                    canvas.sizing_loop = msg == WM_ENTERSIZEMOVE;
                    if !canvas.sizing_loop && std::mem::take(&mut canvas.resizing) {
                        canvas.end_live_frame(main);
                    }
                }
                return LRESULT(0);
            }
            WM_TIMER if w.0 == LIVE_FRAME => {
                let _ = KillTimer(Some(hwnd), LIVE_FRAME);
                if let Some(canvas) = PREVIEW.with_borrow(Weak::upgrade)
                    && let Ok(mut canvas) = canvas.try_borrow_mut()
                    && canvas.hwnd == hwnd
                    && std::mem::take(&mut canvas.frame_pending)
                {
                    canvas.redraw(main);
                }
                return LRESULT(0);
            }
            WM_TIMER if matches!(w.0, HIDE_TOP | HIDE_BOTTOM) => {
                let _ = KillTimer(Some(hwnd), w.0);
                if let Some(canvas) = PREVIEW.with_borrow(Weak::upgrade)
                    && let Ok(mut canvas) = canvas.try_borrow_mut()
                    && canvas.hwnd == hwnd
                {
                    let pending = std::mem::take(&mut canvas.hide_pending[w.0 - HIDE_TOP]);
                    let fixed = if w.0 == HIDE_TOP {
                        canvas.bars.pin_top
                    } else {
                        canvas.bars.pin_bottom
                    };
                    if !pending || canvas.revealed || fixed {
                        return LRESULT(0);
                    }
                    if w.0 == HIDE_TOP {
                        canvas.bars.top = false;
                    } else {
                        canvas.bars.bottom = false;
                    }
                    canvas.redraw(main);
                }
                return LRESULT(0);
            }
            WM_SIZE if w.0 as u32 != SIZE_MINIMIZED => {
                if let Some(canvas) = PREVIEW.with_borrow(Weak::upgrade)
                    && let Ok(mut canvas) = canvas.try_borrow_mut()
                    && canvas.hwnd == hwnd
                {
                    if canvas.sizing_loop {
                        if !canvas.resizing {
                            canvas.resizing = true;
                            canvas.outline = None;
                            let _ = SetWindowRgn(hwnd, None, false);
                        }
                        canvas.request_live_frame(main);
                    } else {
                        canvas.redraw(main);
                    }
                }
                return LRESULT(0);
            }
            WM_COMMAND => Some(w.0 & 0xffff),
            WM_KEYDOWN => match w.0 {
                0x46 | 0x7a | 0x1b if l.0 & (1 << 30) != 0 => return LRESULT(0),
                0x46 if GetKeyState(VK_CONTROL.0 as i32) >= 0 => Some(TOGGLE_IMMERSIVE),
                0x7a => Some(FULLSCREEN),
                0x1b if in_fullscreen(hwnd) => Some(FULLSCREEN),
                0x1b if is_immersive(hwnd) => Some(TOGGLE_IMMERSIVE),
                0x1b => {
                    let _ = DestroyWindow(hwnd);
                    return LRESULT(0);
                }
                0x25 => Some(PREVIOUS),
                0x27 => Some(NEXT),
                0x6b | 0xbb => Some(ZOOM_IN),
                0x6d | 0xbd => Some(ZOOM_OUT),
                0x30 | 0x60 => Some(RESET),
                0x43 if GetKeyState(VK_CONTROL.0 as i32) < 0 => Some(COPY),
                _ => None,
            },
            WM_MOUSEWHEEL => Some(if (w.0 >> 16) as i16 > 0 {
                ZOOM_IN
            } else {
                ZOOM_OUT
            }),
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_MOUSEMOVE | WM_LBUTTONUP | WM_CAPTURECHANGED
            | LEAVE => {
                let Some(canvas) = PREVIEW.with_borrow(Weak::upgrade) else {
                    return LRESULT(0);
                };
                let Ok(mut canvas) = canvas.try_borrow_mut() else {
                    return LRESULT(0);
                };
                let scale = GetDpiForWindow(hwnd).max(96) as f32 / 96.;
                let x = l.0 as i16 as f32 / scale;
                let y = (l.0 >> 16) as i16 as f32 / scale;
                if canvas.bars.immersive
                    && (msg == LEAVE || (msg == WM_MOUSEMOVE && GetCapture() != hwnd))
                {
                    if msg == WM_MOUSEMOVE {
                        let _ = TrackMouseEvent(&mut TRACKMOUSEEVENT {
                            cbSize: size_of::<TRACKMOUSEEVENT>() as _,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        });
                    }
                    canvas.reveal(main, x, y, msg == LEAVE);
                }
                let hit = canvas
                    .spots
                    .iter()
                    .find(|(r, _)| r.contains(x, y))
                    .map(|(_, a)| *a);
                if msg == WM_CAPTURECHANGED {
                    canvas.pressed = None;
                    canvas.anchor = None;
                    if std::mem::take(&mut canvas.panning) {
                        canvas.end_live_frame(main);
                    }
                    return LRESULT(0);
                }
                if msg == WM_LBUTTONDBLCLK && hit.is_none() {
                    let _ = PostMessageW(Some(main), EVENT, WPARAM(FULLSCREEN), l);
                } else if matches!(msg, WM_LBUTTONDOWN | WM_LBUTTONDBLCLK) {
                    canvas.pressed = hit;
                    canvas.anchor = hit.is_none().then_some((x, y));
                    canvas.pan_at_press = canvas.pan;
                    canvas.moved = false;
                    SetCapture(hwnd);
                } else if msg == WM_LBUTTONUP && GetCapture() == hwnd {
                    let pressed = canvas.pressed.take();
                    if pressed == hit && matches!(hit, Some(Action::PinTop | Action::PinBottom)) {
                        if hit == Some(Action::PinTop) {
                            canvas.bars.pin_top = !canvas.bars.pin_top;
                        } else {
                            canvas.bars.pin_bottom = !canvas.bars.pin_bottom;
                        }
                        canvas.revealed = false;
                        if canvas.bars.immersive {
                            canvas.reveal(main, x, y, false);
                        }
                        canvas.redraw(main);
                    } else if canvas.bars.immersive
                        && canvas.anchor.is_some()
                        && !canvas.moved
                        && hit.is_none()
                    {
                        canvas.revealed = !canvas.revealed;
                        canvas.bars.top = canvas.revealed || canvas.bars.pin_top;
                        canvas.bars.bottom = canvas.revealed || canvas.bars.pin_bottom;
                        canvas.bars.side = None;
                        canvas.redraw(main);
                    }
                    drop(canvas);
                    let _ = ReleaseCapture();
                    if pressed == hit {
                        let action = match hit {
                            Some(Action::Close) => {
                                let _ = DestroyWindow(hwnd);
                                return LRESULT(0);
                            }
                            Some(Action::Min) => {
                                let _ = ShowWindow(hwnd, SW_MINIMIZE);
                                return LRESULT(0);
                            }
                            Some(Action::Previous) => PREVIOUS,
                            Some(Action::Next) => NEXT,
                            Some(Action::Zoom(-1)) => ZOOM_OUT,
                            Some(Action::Zoom(1)) => ZOOM_IN,
                            Some(Action::Reset) => RESET,
                            Some(Action::Copy) => COPY,
                            _ => return LRESULT(0),
                        };
                        let _ = PostMessageW(Some(main), EVENT, WPARAM(action), l);
                    }
                } else if msg == WM_MOUSEMOVE && GetCapture() == hwnd {
                    if let Some(anchor) = canvas.anchor {
                        canvas.moved |= (x - anchor.0).hypot(y - anchor.1) > 4.;
                        if canvas.moved {
                            if canvas.bars.immersive && !canvas.fullscreen && canvas.zoom <= 1. {
                                drop(canvas);
                                if let Err(error) = super::dpi::drag(hwnd, anchor, scale) {
                                    eprintln!("移动图片窗口失败 · {error}");
                                }
                            } else if canvas.zoom > 1. {
                                canvas.pan = [
                                    canvas.pan_at_press[0] + x - anchor.0,
                                    canvas.pan_at_press[1] + y - anchor.1,
                                ];
                                canvas.panning = true;
                                canvas.request_live_frame(main);
                            }
                        }
                    }
                } else {
                    let hover = if msg == LEAVE { None } else { hit };
                    if hover.is_some() {
                        let _ = TrackMouseEvent(&mut TRACKMOUSEEVENT {
                            cbSize: size_of::<TRACKMOUSEEVENT>() as _,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        });
                        if let Ok(hand) = LoadCursorW(None, IDC_HAND) {
                            SetCursor(Some(hand));
                        }
                    }
                    if canvas.bars.hover != hover {
                        canvas.bars.hover = hover;
                        if canvas.paint().is_err() {
                            let _ = PostMessageW(Some(main), EVENT, WPARAM(REPAINT), l);
                        }
                    }
                }
                return LRESULT(0);
            }
            WM_ERASEBKGND => return LRESULT(1),
            _ => None,
        };
        if let Some(command) = command {
            let _ = PostMessageW(Some(main), EVENT, WPARAM(command), l);
            LRESULT(0)
        } else {
            DefWindowProcW(hwnd, msg, w, l)
        }
    }
}

fn is_immersive(hwnd: HWND) -> bool {
    PREVIEW.with_borrow(Weak::upgrade).is_some_and(|canvas| {
        canvas
            .try_borrow()
            .is_ok_and(|c| c.hwnd == hwnd && c.bars.immersive)
    })
}
fn in_fullscreen(hwnd: HWND) -> bool {
    PREVIEW.with_borrow(Weak::upgrade).is_some_and(|canvas| {
        canvas
            .try_borrow()
            .is_ok_and(|c| c.hwnd == hwnd && c.fullscreen)
    })
}

struct Window(HWND);

impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            if IsWindow(Some(self.0)).as_bool() {
                let _ = DestroyWindow(self.0);
            }
        }
    }
}

pub struct PictureWindow {
    window: Window,
    _target: DesktopWindowTarget,
    canvas: Rc<RefCell<Canvas>>,
    request: PictureRequest,
    original: [u32; 2],
    normal_bounds: Option<RECT>,
    before_fullscreen: Option<RECT>,
}

struct Canvas {
    hwnd: HWND,
    layer: Layer,
    image: Rc<Bitmap>,
    colors: Palette,
    font_scale: f32,
    outline: Option<super::dpi::Layout>,
    title: String,
    spots: view::Spots,
    pressed: Option<Action>,

    fullscreen: bool,
    bars: view::PictureOverlay,
    hide_pending: [bool; 2],
    revealed: bool,
    anchor: Option<(f32, f32)>,
    moved: bool,
    zoom: f32,
    pan: [f32; 2],
    pan_at_press: [f32; 2],
    sizing_loop: bool,
    resizing: bool,
    panning: bool,
    frame_pending: bool,
}

impl PictureWindow {
    pub fn request(&self) -> &PictureRequest {
        &self.request
    }

    pub fn show(
        slot: &mut Option<Self>,
        main: HWND,
        gfx: &Rc<Gfx>,
        state: &State,
        request: PictureRequest,
        pixels: &image::RgbaImage,
        original: [u32; 2],
    ) -> Result<()> {
        let opening = !slot.as_ref().is_some_and(Self::alive);
        let image = view::bitmap(pixels);
        let caption = format!("{}    ·    {} × {}", request.name, original[0], original[1]);
        if let Some(picture) = slot.as_mut().filter(|picture| picture.alive()) {
            picture.request = request;
            let mut canvas = picture.canvas.borrow_mut();
            canvas.image = image;
            canvas.title = caption;
            picture.original = original;
            canvas.zoom = 1.;
            canvas.pan = [0.; 2];
        } else {
            let window = Self::create(main)?;
            let mut normal = RECT::default();
            unsafe { GetWindowRect(window.0, &mut normal)? };
            let target = gfx.compositor.cast::<ICompositorDesktopInterop>()?;
            let target = unsafe { target.CreateDesktopWindowTarget(window.0, true)? };
            let layer = gfx.layer()?;
            target.SetRoot(&layer.visual)?;
            let canvas = Rc::new(RefCell::new(Canvas {
                hwnd: window.0,
                layer,
                image,
                colors: view::colors(state),
                font_scale: state.prefs.font_scale,
                outline: None,
                title: caption,
                spots: vec![],
                pressed: None,
                fullscreen: false,
                bars: view::PictureOverlay {
                    immersive: true,
                    ..Default::default()
                },
                hide_pending: [false; 2],
                revealed: false,
                anchor: None,
                moved: false,
                zoom: 1.,
                pan: Default::default(),
                pan_at_press: [0.; 2],
                sizing_loop: false,
                resizing: false,
                panning: false,
                frame_pending: false,
            }));
            *slot = Some(Self {
                window,
                _target: target,
                canvas,
                request,
                original,
                normal_bounds: Some(normal),
                before_fullscreen: None,
            });
        }
        let picture = slot.as_mut().unwrap();
        let hwnd = picture.window.0;
        unsafe {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
        }
        if picture.normal_bounds.is_some() && picture.before_fullscreen.is_none() {
            picture.fit_window()?;
        }
        picture.paint(state)?;
        if opening {
            smooth_compose::glass::fade(
                &picture.canvas.borrow().layer.visual,
                Some(0.35),
                1.,
                state.motion().content_in(),
                std::time::Duration::ZERO,
            )?;
        }
        PREVIEW.set(Rc::downgrade(&picture.canvas));
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
        }
        Ok(())
    }

    fn create(main: HWND) -> Result<Window> {
        unsafe {
            let instance = GetModuleHandleW(None)?.into();
            let class = w!("PineZipSmoothPicture");
            let wc = WNDCLASSW {
                style: CS_DBLCLKS,
                hInstance: instance,
                lpfnWndProc: Some(proc),
                lpszClassName: class,
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                ..Default::default()
            };
            if RegisterClassW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                return Err(windows::core::Error::from_thread());
            }
            let monitor = MonitorFromWindow(main, MONITOR_DEFAULTTONEAREST);
            let work = super::dpi::work_area(monitor)?;
            let scale = GetDpiForWindow(main) as f32 / 96.;
            let width = ((820. * scale).round() as i32).min(work.right - work.left);
            let height = ((590. * scale).round() as i32).min(work.bottom - work.top);
            let x = work.left + (work.right - work.left - width) / 2;
            let y = work.top + (work.bottom - work.top - height) / 2;
            let window = Window(CreateWindowExW(
                WS_EX_APPWINDOW | WS_EX_NOREDIRECTIONBITMAP,
                class,
                &HSTRING::from(crate::language::tr("图片预览")),
                WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_THICKFRAME,
                x,
                y,
                width,
                height,
                None,
                None,
                Some(instance),
                None,
            )?);
            SetWindowLongPtrW(window.0, GWLP_USERDATA, main.0 as isize);
            // This window has no text input. Keep letter shortcuts local to the viewer.
            use windows::Win32::UI::Input::Ime::{HIMC, ImmAssociateContext};
            let _ = ImmAssociateContext(window.0, HIMC::default());
            Ok(window)
        }
    }

    pub fn finish_fade(&self) -> Result<()> {
        smooth_compose::glass::fade(
            &self.canvas.borrow().layer.visual,
            None,
            1.,
            std::time::Duration::ZERO,
            std::time::Duration::ZERO,
        )
    }
    pub fn alive(&self) -> bool {
        unsafe { IsWindow(Some(self.window.0)).as_bool() }
    }

    pub fn paint(&self, state: &State) -> Result<()> {
        let title = HSTRING::from(format!(
            "{} · {}",
            self.request.name.replace('\0', "�"),
            crate::language::tr("图片预览"),
        ));
        unsafe { SetWindowTextW(self.window.0, &title)? };
        let mut canvas = self.canvas.borrow_mut();
        canvas.colors = view::colors(state);
        canvas.font_scale = state.prefs.font_scale;
        canvas.paint()
    }
}

impl Canvas {
    fn request_live_frame(&mut self, main: HWND) {
        if !self.frame_pending {
            self.frame_pending = unsafe { SetTimer(Some(self.hwnd), LIVE_FRAME, 10, None) } != 0;
            if !self.frame_pending {
                self.redraw(main);
            }
        }
    }

    fn end_live_frame(&mut self, main: HWND) {
        self.frame_pending = false;
        unsafe {
            let _ = KillTimer(Some(self.hwnd), LIVE_FRAME);
        }
        self.redraw(main);
    }
    fn reset_bars(&mut self) {
        self.revealed = false;
        self.hide_pending = [false; 2];
        self.bars.top = self.bars.pin_top;
        self.bars.bottom = self.bars.pin_bottom;
        self.bars.side = None;
        self.bars.hover = None;
    }
    fn redraw(&mut self, main: HWND) {
        if let Err(error) = self.paint() {
            eprintln!("图片预览重绘失败 · {error}");
            unsafe {
                let _ = PostMessageW(Some(main), EVENT, WPARAM(REPAINT), LPARAM(0));
            }
        }
    }

    fn reveal(&mut self, main: HWND, x: f32, y: f32, left: bool) {
        let Ok((w, h, _)) = self.dimensions() else {
            return;
        };
        let previous = self.bars;
        if !self.revealed {
            for (timer, visible, hot, fixed) in [
                (HIDE_TOP, &mut self.bars.top, y <= 80., self.bars.pin_top),
                (
                    HIDE_BOTTOM,
                    &mut self.bars.bottom,
                    y >= h - 100.,
                    self.bars.pin_bottom,
                ),
            ] {
                let pending = &mut self.hide_pending[timer - HIDE_TOP];
                unsafe {
                    if fixed || (hot && !left) {
                        if std::mem::take(pending) {
                            let _ = KillTimer(Some(self.hwnd), timer);
                        }
                        *visible = true;
                    } else if *visible && !*pending {
                        *pending = SetTimer(Some(self.hwnd), timer, 280, None) != 0;
                        *visible = *pending;
                    }
                }
            }
        }
        self.bars.side = if left || y <= 76. || y >= h - 76. {
            None
        } else if x <= 72. {
            Some(Action::Previous)
        } else if x >= w - 72. {
            Some(Action::Next)
        } else {
            None
        };
        if self.bars != previous {
            self.redraw(main);
        }
    }

    fn dimensions(&self) -> Result<(f32, f32, f32)> {
        let mut bounds = RECT::default();
        unsafe { GetClientRect(self.hwnd, &mut bounds)? };
        let scale = unsafe { GetDpiForWindow(self.hwnd) }.max(96) as f32 / 96.;
        Ok((
            (bounds.right - bounds.left) as f32 / scale,
            (bounds.bottom - bounds.top) as f32 / scale,
            scale,
        ))
    }

    fn paint(&mut self) -> Result<()> {
        let (w, h, scale) = self.dimensions()?;
        if w <= 52. || h <= 144. {
            return Ok(());
        }
        let layout = super::dpi::Layout {
            scale,
            width: (w * scale).round() as i32,
            height: (h * scale).round() as i32,
        };
        if !self.resizing && self.outline != Some(layout) {
            if self.fullscreen {
                if unsafe { SetWindowRgn(self.hwnd, None, true) } == 0 {
                    return Err(windows::core::Error::from_thread());
                }
            } else {
                layout.region(self.hwnd)?;
            }
            self.outline = Some(layout);
        }
        let bounds = rect(0., 0., w, h);
        let image_area = if self.bars.immersive {
            bounds
        } else {
            bounds.inset(26., 72.)
        };
        let fit = (image_area.w / self.image.w as f32).min(image_area.h / self.image.h as f32);
        let width = self.image.w as f32 * fit * self.zoom;
        let height = self.image.h as f32 * fit * self.zoom;
        let max_x = ((width - image_area.w) / 2.).max(0.);
        let max_y = ((height - image_area.h) / 2.).max(0.);
        self.pan[0] = self.pan[0].clamp(-max_x, max_x);
        self.pan[1] = self.pan[1].clamp(-max_y, max_y);
        let draw = |p: &mut smooth_compose::Painter| {
            if self.bars.immersive {
                self.spots.clear();
                p.fill(bounds, 0., smooth_shapes::color::Color::BLACK);
            } else {
                self.spots = view::picture_chrome(
                    p,
                    self.colors,
                    bounds,
                    &self.title,
                    self.zoom,
                    self.bars,
                    self.font_scale,
                );
            }
            p.clip(image_area);
            let image_bounds = rect(
                image_area.cx() + self.pan[0] - width / 2.,
                image_area.cy() + self.pan[1] - height / 2.,
                width,
                height,
            );
            if self.resizing || self.panning {
                p.image_fit_live(&self.image, image_bounds);
            } else {
                p.image_fit(&self.image, image_bounds, 1.);
            }
            p.unclip();
            if self.bars.immersive
                && (self.bars.top || self.bars.bottom || self.bars.side.is_some())
            {
                self.spots = view::picture_chrome(
                    p,
                    self.colors,
                    bounds,
                    &self.title,
                    self.zoom,
                    self.bars,
                    self.font_scale,
                );
            }
        };
        if self.resizing {
            self.layer.paint_resizing(w, h, scale, draw)
        } else {
            self.layer.paint(w, h, scale, draw)
        }
    }
}

impl PictureWindow {
    fn bounds(&self) -> Result<RECT> {
        let mut r = RECT::default();
        unsafe {
            GetWindowRect(self.window.0, &mut r)?;
        }
        Ok(r)
    }

    fn place(&self, r: RECT) -> Result<()> {
        unsafe {
            SetWindowPos(
                self.window.0,
                None,
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_NOACTIVATE | SWP_NOZORDER,
            )
        }
    }

    fn fit_window(&self) -> Result<()> {
        let r = self.bounds()?;
        let monitor = unsafe { MonitorFromWindow(self.window.0, MONITOR_DEFAULTTONEAREST) };
        let work = super::dpi::work_area(monitor)?;
        let ratio = self.original[0] as f64 / self.original[1].max(1) as f64;
        let area = (r.right - r.left) as f64 * (r.bottom - r.top) as f64;
        let height = (area / ratio)
            .sqrt()
            .min((work.right - work.left) as f64 / ratio)
            .min((work.bottom - work.top) as f64);
        let dpi = unsafe { GetDpiForWindow(self.window.0) }.max(96) as i32;
        let w = ((height * ratio).round() as i32)
            .max(340 * dpi / 96)
            .min(work.right - work.left);
        let h = (height.round() as i32)
            .max(220 * dpi / 96)
            .min(work.bottom - work.top);
        let left = ((r.left + r.right - w) / 2).clamp(work.left, work.right - w);
        let top = ((r.top + r.bottom - h) / 2).clamp(work.top, work.bottom - h);
        self.place(RECT {
            left,
            top,
            right: left + w,
            bottom: top + h,
        })
    }

    fn toggle_fullscreen(&mut self) -> Result<()> {
        let saved = self.before_fullscreen;
        let current = self.bounds()?;
        let target = if let Some(bounds) = saved {
            bounds
        } else {
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as _,
                ..Default::default()
            };
            unsafe {
                GetMonitorInfoW(
                    MonitorFromWindow(self.window.0, MONITOR_DEFAULTTONEAREST),
                    &mut info,
                )
                .ok()?;
            }
            info.rcMonitor
        };
        self.place(target)?;
        self.before_fullscreen = saved.is_none().then_some(current);
        let mut canvas = self.canvas.borrow_mut();
        canvas.fullscreen = self.before_fullscreen.is_some();
        canvas.outline = None;
        canvas.reset_bars();
        canvas.paint()
    }

    fn toggle_immersive(&mut self) -> Result<()> {
        let entering = self.normal_bounds.is_none();
        if entering {
            let normal = self.before_fullscreen.unwrap_or(self.bounds()?);
            if self.before_fullscreen.is_none() {
                self.fit_window()?;
            }
            self.normal_bounds = Some(normal);
        } else if let Some(normal) = self.normal_bounds {
            if self.before_fullscreen.is_some() {
                self.before_fullscreen = Some(normal);
            } else {
                self.place(normal)?;
            }
            self.normal_bounds = None;
        }
        let mut canvas = self.canvas.borrow_mut();
        canvas.bars.immersive = entering;
        canvas.reset_bars();
        canvas.bars.hover = None;
        canvas.pressed = None;
        canvas.zoom = 1.;
        canvas.pan = [0.; 2];
        canvas.paint()
    }

    pub fn interact(&mut self, event: usize, state: &mut State) -> Result<()> {
        match event {
            REPAINT => self.paint(state)?,
            TOGGLE_IMMERSIVE => self.toggle_immersive()?,
            FULLSCREEN => self.toggle_fullscreen()?,
            PREVIOUS | NEXT => state.adjacent_picture(&self.request, event == NEXT),
            COPY => {
                let [width, height] = self.original;
                if let Err(error) =
                    crate::copy_text(&format!("{} · {width} × {height}", self.request.name))
                {
                    state.e.status = error;
                }
            }
            ZOOM_IN | ZOOM_OUT => {
                let step = if event == ZOOM_IN { 1.2 } else { 1. / 1.2 };
                let mut canvas = self.canvas.borrow_mut();
                canvas.zoom = (canvas.zoom * step).clamp(0.2, 12.);
                canvas.paint()?;
            }
            RESET => {
                let mut canvas = self.canvas.borrow_mut();
                canvas.zoom = 1.;
                canvas.pan = [0.; 2];
                canvas.paint()?;
            }
            _ => {}
        }
        Ok(())
    }
}
