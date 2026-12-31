//! Window coordinates are physical pixels. The view and drag anchor stay in DIPs.
use super::*;
use std::cell::Cell;

pub const REFLOW: u32 = WM_APP + 3;
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WindowSize {
    pub preferred: (f32, f32),
    pub minimum: (f32, f32),
    pub expanded: bool,
}

impl WindowSize {
    pub fn for_state(state: &State) -> Self {
        let home = state.page == Page::Home;
        let (preferred, minimum, saved) = if home {
            ((view::W, view::H), (view::W, view::H), state.prefs.home_window_size)
        } else {
            (view::DESK, view::MIN_WORKSPACE, state.prefs.window_size)
        };
        Self {
            preferred: saved.map_or(preferred, |[w, h]| (w, h)),
            minimum,
            expanded: !home && state.prefs.window_maximized,
        }
    }
}

thread_local! {
    // The RECT passed to WM_DPICHANGED is only valid during the callback.
    static SUGGESTION: Cell<Option<(u32, RECT)>> = const { Cell::new(None) };
}

pub unsafe fn suggest(hwnd: HWND, w: WPARAM, l: LPARAM) {
    if let Some(bounds) = unsafe { (l.0 as *const RECT).as_ref() } {
        SUGGESTION.set(Some((w.0 as u16 as u32, *bounds)));
        // Wake GetMessage even when delivered by a synchronous SendMessage.
        let _ = unsafe { PostMessageW(Some(hwnd), REFLOW, WPARAM(0), LPARAM(0)) };
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Layout {
    pub scale: f32,
    pub width: i32,
    pub height: i32,
}

impl Layout {
    pub fn fit(dpi: u32, work: RECT, size: WindowSize) -> Self {
        let w = (work.right - work.left).max(1);
        let h = (work.bottom - work.top).max(1);
        // Only a work area smaller than the minimum layout can reduce the UI scale.
        let scale = (dpi.max(1) as f32 / 96.)
            .min(w as f32 / size.minimum.0)
            .min(h as f32 / size.minimum.1);
        let target = |preferred: f32, minimum: f32, available: i32| {
            if size.expanded {
                available
            } else {
                ((preferred.max(minimum) * scale).ceil() as i32).min(available)
            }
        };
        Self {
            scale,
            width: target(size.preferred.0, size.minimum.0, w),
            height: target(size.preferred.1, size.minimum.1, h),
        }
    }

    pub fn from_client(hwnd: HWND, scale: f32) -> WinResult<Self> {
        let mut client = RECT::default();
        unsafe { GetClientRect(hwnd, &mut client)? };
        Ok(Self {
            scale,
            width: (client.right - client.left).max(1),
            height: (client.bottom - client.top).max(1),
        })
    }

    pub fn viewport(self) -> (f32, f32) {
        (self.width as f32 / self.scale, self.height as f32 / self.scale)
    }

    fn origin(self, suggested: RECT, work: RECT) -> (i32, i32) {
        (
            suggested.left.clamp(work.left, work.right - self.width),
            suggested.top.clamp(work.top, work.bottom - self.height),
        )
    }

    pub fn region(self, hwnd: HWND) -> WinResult<()> {
        unsafe {
            let d = (44. * self.scale).round() as i32;
            let r = CreateRoundRectRgn(0, 0, self.width + 1, self.height + 1, d, d);
            if r.is_invalid() {
                return Err(windows::core::Error::from_thread());
            }
            if SetWindowRgn(hwnd, Some(r), true) == 0 {
                let error = windows::core::Error::from_thread();
                let _ = DeleteObject(r.into());
                return Err(error);
            }
        }
        Ok(())
    }
}

pub fn work_area(monitor: HMONITOR) -> WinResult<RECT> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as _,
        ..Default::default()
    };
    unsafe { GetMonitorInfoW(monitor, &mut info).ok()? };
    if info.rcWork.right > info.rcWork.left && info.rcWork.bottom > info.rcWork.top {
        Ok(info.rcWork)
    } else {
        Ok(info.rcMonitor)
    }
}

pub fn refresh(
    hwnd: HWND,
    previous: &mut RECT,
    msg: u32,
    size: WindowSize,
    restore_origin: Option<POINT>,
) -> WinResult<Option<Layout>> {
    unsafe {
        if IsIconic(hwnd).as_bool() {
            SUGGESTION.set(None);
            return Ok(None);
        }
        let change = if msg == REFLOW {
            SUGGESTION.take()
        } else {
            None
        };
        if msg == REFLOW && change.is_none() {
            return Ok(None);
        }
        let mut current = RECT::default();
        GetWindowRect(hwnd, &mut current)?;
        let (dpi, mut suggested) = change.unwrap_or_else(|| (GetDpiForWindow(hwnd), current));
        let work = work_area(MonitorFromRect(&suggested, MONITOR_DEFAULTTONEAREST))?;
        // Crossing two monitors with identical DPI can still change the usable size.
        if msg == WM_MOVE && work == *previous {
            return Ok(None);
        }
        *previous = work;
        let layout = Layout::fit(dpi, work, size);
        if let Some(origin) = restore_origin {
            suggested.left = origin.x;
            suggested.top = origin.y;
        }
        let (x, y) = layout.origin(suggested, work);
        if (x, y, layout.width, layout.height)
            != (
                current.left,
                current.top,
                current.right - current.left,
                current.bottom - current.top,
            )
        {
            SetWindowPos(
                hwnd,
                None,
                x,
                y,
                layout.width,
                layout.height,
                SWP_NOZORDER | SWP_NOACTIVATE,
            )?;
        }
        Ok(Some(layout))
    }
}

#[derive(Clone, Copy)]
pub struct Corner {
    left: bool,
    top: bool,
}

impl Corner {
    pub fn hit(x: f32, y: f32, (width, height): (f32, f32)) -> Option<Self> {
        const GRIP: f32 = 22.;
        let left = x < GRIP;
        let top = y < GRIP;
        ((left || x >= width - GRIP) && (top || y >= height - GRIP)).then_some(Self { left, top })
    }

    pub fn cursor(self) -> windows::core::PCWSTR {
        if self.left == self.top {
            IDC_SIZENWSE
        } else {
            IDC_SIZENESW
        }
    }

    pub fn begin(self, hwnd: HWND) -> WinResult<ResizeDrag> {
        let mut bounds = RECT::default();
        let mut pointer = POINT::default();
        unsafe {
            GetWindowRect(hwnd, &mut bounds)?;
            GetCursorPos(&mut pointer)?;
        }
        Ok(ResizeDrag { corner: self, bounds, pointer })
    }
}

pub struct ResizeDrag {
    corner: Corner,
    bounds: RECT,
    pointer: POINT,
}

impl ResizeDrag {
    fn bounds_at(&self, pointer: POINT, work: RECT, minimum: (i32, i32)) -> RECT {
        let mut bounds = self.bounds;
        let dx = pointer.x - self.pointer.x;
        let dy = pointer.y - self.pointer.y;
        if self.corner.left {
            let limit = (bounds.right - minimum.0).max(work.left);
            bounds.left = (bounds.left + dx).clamp(work.left, limit);
        } else {
            let limit = (bounds.left + minimum.0).min(work.right);
            bounds.right = (bounds.right + dx).clamp(limit, work.right);
        }
        if self.corner.top {
            let limit = (bounds.bottom - minimum.1).max(work.top);
            bounds.top = (bounds.top + dy).clamp(work.top, limit);
        } else {
            let limit = (bounds.top + minimum.1).min(work.bottom);
            bounds.bottom = (bounds.bottom + dy).clamp(limit, work.bottom);
        }
        bounds
    }

    pub fn update(&self, hwnd: HWND, work: RECT, size: WindowSize, scale: f32) -> WinResult<Layout> {
        let mut pointer = POINT::default();
        unsafe { GetCursorPos(&mut pointer)? };
        let minimum = (
            (size.minimum.0 * scale).ceil() as i32,
            (size.minimum.1 * scale).ceil() as i32,
        );
        let bounds = self.bounds_at(pointer, work, minimum);
        let layout = Layout {
            scale,
            width: (bounds.right - bounds.left).max(1),
            height: (bounds.bottom - bounds.top).max(1),
        };
        unsafe {
            let mut current = RECT::default();
            GetWindowRect(hwnd, &mut current)?;
            if current != bounds {
                SetWindowPos(
                    hwnd, None, bounds.left, bounds.top, layout.width, layout.height,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                )?;
            }
        }
        Ok(layout)
    }
}

// A native modal move loop would block the outer compositor event loop during drag.
pub fn drag(hwnd: HWND, anchor: (f32, f32), scale: f32) -> WinResult<()> {
    unsafe {
        if GetCapture() != hwnd {
            return Ok(());
        }
        let mut p = POINT::default();
        GetCursorPos(&mut p)?;
        let x = p.x - (anchor.0 * scale).round() as i32;
        let y = p.y - (anchor.1 * scale).round() as i32;
        let mut bounds = RECT::default();
        GetWindowRect(hwnd, &mut bounds)?;
        if (x, y) == (bounds.left, bounds.top) {
            return Ok(());
        }
        SetWindowPos(
            hwnd,
            None,
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn physical_size_and_hit_testing_roundtrip() {
        let work = RECT {
            left: 0,
            top: 0,
            right: 3840,
            bottom: 2160,
        };
        for (dpi, s) in [(96, 1.), (120, 1.25), (144, 1.5), (192, 2.), (96, 1.)] {
            let layout = Layout::fit(dpi, work, WindowSize::for_state(&State::default()));
            assert_eq!(layout.scale, s);
            assert_eq!(
                (layout.width, layout.height),
                ((W * s) as i32, (H * s) as i32)
            );
            let hit = rect(30., 15., 40., 32.);
            let physical = scaled(hit, layout.scale);
            assert!(hit.contains(physical.cx() / s, physical.cy() / s));
        }
    }
    #[test]
    fn workspace_size_and_maximize_keep_the_monitor_dpi() {
        let work = RECT { right: 3000, bottom: 1900, ..Default::default() };
        let size = WindowSize {
            preferred: (1728., 1128.),
            minimum: view::MIN_WORKSPACE,
            expanded: false,
        };
        let normal = Layout::fit(120, work, size);
        assert_eq!(normal.scale, 1.25);
        assert_eq!(normal.viewport(), size.preferred);
        let expanded = Layout::fit(120, work, WindowSize { expanded: true, ..size });
        assert_eq!((expanded.width, expanded.height), (3000, 1900));
        assert_eq!(expanded.scale, normal.scale);
    }

    #[test]
    fn each_corner_resizes_width_and_height_independently() {
        let bounds = RECT { left: 500, top: 200, right: 2100, bottom: 1200 };
        let work = RECT { right: 2560, bottom: 1440, ..Default::default() };
        let minimum = (1152, 704);
        for left in [false, true] {
            for top in [false, true] {
                let drag = ResizeDrag {
                    corner: Corner { left, top },
                    bounds,
                    pointer: POINT::default(),
                };
                let moved = drag.bounds_at(
                    POINT { x: if left { -100 } else { 100 }, y: 0 },
                    work,
                    minimum,
                );
                assert_eq!(moved.right - moved.left, 1700);
                assert_eq!((moved.top, moved.bottom), (bounds.top, bounds.bottom));
                assert_eq!(
                    if left { moved.right } else { moved.left },
                    if left { bounds.right } else { bounds.left },
                );
                let shrunk = drag.bounds_at(
                    POINT { x: if left { 1500 } else { -1500 }, y: if top { 1500 } else { -1500 } },
                    work,
                    minimum,
                );
                assert_eq!((shrunk.right - shrunk.left, shrunk.bottom - shrunk.top), minimum);
                assert_eq!(
                    if top { shrunk.bottom } else { shrunk.top },
                    if top { bounds.bottom } else { bounds.top },
                );
            }
        }
    }

    #[test]
    fn clamped_position_preserves_negative_virtual_desktop_coordinates() {
        let work = RECT {
            left: -1920,
            top: -200,
            right: 0,
            bottom: 880,
        };
        let layout = Layout::fit(120, work, WindowSize::for_state(&State::default()));
        assert_eq!(
            layout.origin(
                RECT {
                    left: -1650,
                    top: -90,
                    ..work
                },
                work
            ),
            (-1650, -90)
        );
        assert_eq!(
            layout.origin(
                RECT {
                    left: -40,
                    top: -700,
                    ..work
                },
                work
            ),
            (-layout.width, -200)
        );
    }
    #[test]
    fn high_dpi_fits_both_narrow_and_short_work_areas() {
        for (right, bottom) in [(640, 870), (1280, 620), (853, 479)] {
            let work = RECT {
                right,
                bottom,
                ..Default::default()
            };
            let layout = Layout::fit(192, work, WindowSize::for_state(&State::default()));
            assert!(layout.width <= right && layout.height <= bottom);
            assert!(layout.width == right || layout.height == bottom);
            assert!(layout.scale < 2.);
        }
    }
}

#[cfg(test)]
mod window_tests {
    use super::*;

    // Send the real Win32 message to a hidden, thread-local test window. No change to display settings.
    #[test]
    fn suggested_rect_is_copied_and_reflow_updates_region() -> WinResult<()> {
        unsafe {
            let prior = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let class = w!("PineZipDpiRegression");
            let instance = GetModuleHandleW(None)?.into();
            let wc = WNDCLASSW {
                lpfnWndProc: Some(proc),
                lpszClassName: class,
                hInstance: instance,
                ..Default::default()
            };
            assert_ne!(RegisterClassW(&wc), 0);
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                class,
                class,
                WS_POPUP,
                30,
                30,
                800,
                540,
                None,
                None,
                Some(instance),
                None,
            )?;
            let mut work = work_area(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST))?;
            for dpi in [96, 144, 192, 120] {
                let mut suggestion = RECT {
                    left: work.left + 10,
                    top: work.top + 20,
                    right: work.left + 810,
                    bottom: work.top + 560,
                };
                SendMessageW(
                    hwnd,
                    WM_DPICHANGED,
                    Some(WPARAM(dpi | (dpi << 16))),
                    Some(LPARAM((&raw mut suggestion) as isize)),
                );
                suggestion.left = i32::MAX;
                std::hint::black_box(suggestion);
                let mut m = MSG::default();
                assert!(PeekMessageW(&mut m, Some(hwnd), REFLOW, REFLOW, PM_REMOVE).as_bool());
                let size = WindowSize::for_state(&State::default());
                let layout = refresh(hwnd, &mut work, m.message, size, None)?.expect("reflow");
                assert_eq!(layout, Layout::fit(dpi as u32, work, size));
                layout.region(hwnd)?;
                let mut actual = RECT::default();
                GetWindowRect(hwnd, &mut actual)?;
                assert_eq!(actual.right - actual.left, layout.width);
                assert_eq!(actual.bottom - actual.top, layout.height);
                assert_eq!(actual.left, (work.left + 10).min(work.right - layout.width));
                let mask = CreateRectRgn(0, 0, 0, 0);
                GetWindowRgn(hwnd, mask);
                assert!(PtInRegion(mask, layout.width / 2, layout.height / 2).as_bool());
                assert!(!PtInRegion(mask, 0, 0).as_bool());
                let _ = DeleteObject(mask.into());
            }
            DestroyWindow(hwnd)?;
            UnregisterClassW(class, Some(instance))?;
            let _ = SetThreadDpiAwarenessContext(prior);
        }
        Ok(())
    }
}
