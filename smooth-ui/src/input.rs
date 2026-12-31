//! Smooth-styled dialogs with native keyboard navigation, IME and UI Automation.
use smooth_shapes::color::{Color, Palette};
use std::cell::{Cell, RefCell};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::{Dwm::*, Gdi::*},
        System::{DataExchange::*, LibraryLoader::GetModuleHandleW, Memory::*},
        UI::{
            HiDpi::GetDpiForWindow,
            Shell::{DefSubclassProc, SetWindowSubclass},
        },
        UI::{Input::KeyboardAndMouse::GetActiveWindow, WindowsAndMessaging::*},
    },
    core::{HSTRING, w},
};
use zeroize::Zeroizing;

#[cfg(test)]
thread_local! {
    static ANSWER:std::cell::Cell<Option<&'static str>>=const{std::cell::Cell::new(None)};
    static RESPONSE:std::cell::Cell<Option<(bool,bool)>>=const{std::cell::Cell::new(None)};
    static MASKED:std::cell::Cell<Option<bool>>=const{std::cell::Cell::new(None)};
}
#[cfg(test)]
pub(crate) fn answer_next(text: &'static str) {
    ANSWER.set(Some(text));
    RESPONSE.set(Some((true, true)));
}

thread_local! {
    static APPEARANCE: Cell<Option<(Palette, f32)>> = const { Cell::new(None) };
}

pub fn set_appearance(palette: Palette, font_scale: f32) {
    APPEARANCE.set(Some((palette, font_scale)));
}

fn colorref(color: Color) -> COLORREF {
    let byte = |channel: f32| (channel * 255.).round() as u32;
    COLORREF(byte(color.r) | byte(color.g) << 8 | byte(color.b) << 16)
}

struct Input<'a> {
    title: &'a str,
    initial: &'a str,
    secret: bool,
    answer: RefCell<Option<String>>,
    result: Cell<u16>,
    editing: bool,
    colors: Palette,
    surface: COLORREF,
    background: HBRUSH,
    field: HBRUSH,
}

impl Drop for Input<'_> {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(self.background.into());
            let _ = DeleteObject(self.field.into());
        }
    }
}

unsafe fn paint_button(hwnd: HWND, dc: HDC, data: &Input<'_>) {
    unsafe {
        let mut r = RECT::default();
        if GetClientRect(hwnd, &mut r).is_err() {
            return;
        }
        let state = SendMessageW(hwnd, BM_GETSTATE, None, None).0 as u32;
        let selected = state & BST_PUSHED != 0;
        let primary = GetDlgCtrlID(hwnd) == 1;
        let c = data.colors;
        let base = if primary {
            c.accent
        } else {
            c.tint.0.mix(c.track, c.track.a)
        };
        let fill = CreateSolidBrush(colorref(if selected {
            base.mix(c.text, 0.18)
        } else {
            base
        }));
        let old_brush = SelectObject(dc, fill.into());
        let old_pen = SelectObject(dc, GetStockObject(NULL_PEN));
        let radius = (22 * GetDpiForWindow(hwnd) / 96) as i32;
        let _ = FillRect(dc, &r, data.background);
        let _ = RoundRect(dc, r.left, r.top, r.right, r.bottom, radius, radius);
        SelectObject(dc, old_pen);
        SelectObject(dc, old_brush);
        let _ = DeleteObject(fill.into());
        let font = SendMessageW(hwnd, WM_GETFONT, None, None);
        let old_font = SelectObject(dc, HGDIOBJ(font.0 as _));
        SetTextColor(dc, colorref(if primary { c.on_accent } else { c.text }));
        SetBkMode(dc, TRANSPARENT);
        let mut text = [0u16; 64];
        let n = GetWindowTextW(hwnd, &mut text) as usize;
        let mut rect = r;
        DrawTextW(
            dc,
            &mut text[..n],
            &mut rect,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
        if state & BST_FOCUS != 0 {
            rect.left += 5;
            rect.top += 4;
            rect.right -= 5;
            rect.bottom -= 4;
            let _ = DrawFocusRect(dc, &rect);
        }
        SelectObject(dc, old_font);
    }
}

// Keep the native button styles so Enter and UI Automation keep working.
unsafe extern "system" fn button_proc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    _: usize,
    ptr: usize,
) -> LRESULT {
    unsafe {
        match msg {
            WM_PAINT => {
                let mut paint = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut paint);
                paint_button(hwnd, dc, &*(ptr as *const Input));
                let _ = EndPaint(hwnd, &paint);
                LRESULT(0)
            }
            WM_PRINTCLIENT => {
                paint_button(hwnd, HDC(w.0 as _), &*(ptr as *const Input));
                LRESULT(0)
            }
            _ => DefSubclassProc(hwnd, msg, w, l),
        }
    }
}

unsafe extern "system" fn dialog(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> isize {
    unsafe {
        if msg == WM_INITDIALOG {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, lp.0);
            for id in 1..=3 {
                if let Ok(button) = GetDlgItem(Some(hwnd), id) {
                    let _ = SetWindowSubclass(button, Some(button_proc), 1, lp.0 as usize);
                }
            }
            let data = &*(lp.0 as *const Input);
            let _ = SetWindowTextW(hwnd, &HSTRING::from(data.title));
            for (attribute, value) in [
                (DWMWA_CAPTION_COLOR, data.surface),
                (DWMWA_TEXT_COLOR, colorref(data.colors.text)),
                (DWMWA_BORDER_COLOR, data.surface),
            ] {
                let _ = DwmSetWindowAttribute(hwnd, attribute, (&raw const value).cast(), 4);
            }
            if data.editing && !data.secret {
                let _ = SetDlgItemTextW(hwnd, 10, &HSTRING::from(data.initial));
            }
            #[cfg(test)]
            if let Some((ok, fill)) = RESPONSE.take() {
                if let Ok(edit) = GetDlgItem(Some(hwnd), 10) {
                    MASKED.set(Some(GetWindowLongW(edit, GWL_STYLE) & ES_PASSWORD != 0));
                }
                if fill {
                    let _ = SetDlgItemTextW(
                        hwnd,
                        10,
                        &HSTRING::from(ANSWER.take().unwrap_or("输入中文Ω")),
                    );
                }
                let _ = PostMessageW(
                    Some(hwnd),
                    WM_COMMAND,
                    WPARAM(if ok { 1 } else { 2 }),
                    LPARAM(0),
                );
            }
            return 1;
        }
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Input;
        if ptr.is_null() {
            return 0;
        }
        let data = &*ptr;
        match msg {
            WM_CTLCOLORDLG => return data.background.0 as isize,
            WM_CTLCOLOREDIT | WM_CTLCOLORSTATIC => {
                let dc = HDC(wp.0 as _);
                SetTextColor(dc, colorref(data.colors.text));
                let edit = msg == WM_CTLCOLOREDIT;
                SetBkColor(
                    dc,
                    if edit {
                        colorref(data.colors.tint.0.mix(data.colors.well, data.colors.well.a))
                    } else {
                        data.surface
                    },
                );
                return if edit { data.field } else { data.background }.0 as isize;
            }
            _ => {}
        }
        if msg == WM_CLOSE || (msg == WM_COMMAND && matches!(wp.0 as u16, 1..=3)) {
            let result = if msg == WM_CLOSE { 2 } else { wp.0 as u16 };
            if result == 1 && data.editing {
                let mut buf = Zeroizing::new(vec![0u16; 32769]);
                let n = GetDlgItemTextW(hwnd, 10, &mut buf) as usize;
                data.answer.replace(String::from_utf16(&buf[..n]).ok());
            }
            if data.editing {
                let _ = SetDlgItemTextW(hwnd, 10, w!(""));
            }
            data.result.set(result);
            let _ = EndDialog(hwnd, result as isize);
            return 1;
        }
        0
    }
}

pub fn prompt(title: &str, value: &str, secret: bool) -> Option<String> {
    let caption = title.split(['（', '·']).next().unwrap_or(title).trim();
    show(
        caption,
        title,
        Some(value),
        secret,
        &[(1, crate::language::tr("确定")), (2, crate::language::tr("取消"))],
    )
    .1
}

pub fn message(title: &str, body: &str, buttons: &[(u16, &str)]) -> u16 {
    show(title, body, None, false, buttons).0
}

pub fn confirm(body: &str) -> bool {
    message("Pressa", body, &[(1, crate::language::tr("确定")), (2, crate::language::tr("取消"))]) == 1
}

fn show(
    title: &str,
    body: &str,
    value: Option<&str>,
    secret: bool,
    buttons: &[(u16, &str)],
) -> (u16, Option<String>) {
    let (colors, font_scale) = APPEARANCE
        .get()
        .unwrap_or_else(|| (crate::view::palette(crate::themes::system_dark()), 1.0));
    let surface = colorref(colors.tint.0);
    let field = colorref(colors.tint.0.mix(colors.well, colors.well.a));
    let mut data = Input {
        title,
        initial: value.unwrap_or_default(),
        secret,
        answer: RefCell::new(None),
        result: Cell::new(2),
        editing: value.is_some(),
        colors,
        surface,
        background: unsafe { CreateSolidBrush(surface) },
        field: unsafe { CreateSolidBrush(field) },
    };
    // DWORD-aligned DLGTEMPLATE and three standard controls, in dialog units.
    let mut words = Vec::<u32>::new();
    let mut block = |style: u32, body: &[u16], text: &str, control: bool| {
        words.extend([style, 0]);
        let mut parts = body.to_vec();
        parts.extend(text.encode_utf16().chain([0]));
        if control {
            parts.push(0);
        }
        for pair in parts.chunks(2) {
            words.push(pair[0] as u32 | ((pair.get(1).copied().unwrap_or(0) as u32) << 16));
        }
    };
    let lines = body
        .lines()
        .map(|line| line.chars().count().max(1).div_ceil(44))
        .sum::<usize>();
    let button_width = buttons
        .iter()
        .map(|(_, label)| label.chars().count() as u16 * 4 + 14)
        .max()
        .unwrap_or(60)
        .max(60);
    let button_step = button_width + 6;
    let dialog_width = (buttons.len() as u16 * button_step + 18).max(286);
    let content_width = dialog_width - 24;
    let body_height = (lines.clamp(1, 14) * 13) as u16;
    let controls_y = 12 + body_height;
    let buttons_y = controls_y + if value.is_some() { 27 } else { 8 };
    block(
        (WS_POPUP | WS_CAPTION | WS_SYSMENU).0 | (DS_CENTER | DS_SETFONT) as u32,
        &[
            1 + buttons.len() as u16 + u16::from(value.is_some()),
            0,
            0,
            dialog_width,
            buttons_y + 35,
            0,
            0,
            0,
            (10. * font_scale).round() as u16,
        ],
        "Segoe UI Variable Text",
        false,
    );
    let visible = (WS_CHILD | WS_VISIBLE).0;
    let child = visible | WS_TABSTOP.0;
    block(
        visible,
        &[12, 9, content_width, body_height, 11, 0xffff, 0x82],
        body,
        true,
    );
    if value.is_some() {
        block(
            child
                | WS_BORDER.0
                | ES_AUTOHSCROLL as u32
                | if secret { ES_PASSWORD as u32 } else { 0 },
            &[12, controls_y, content_width, 18, 10, 0xffff, 0x81],
            "",
            true,
        );
    }
    let start = dialog_width - 12 - buttons.len() as u16 * button_step + 6;
    for (i, &(id, label)) in buttons.iter().enumerate() {
        block(
            child
                | if id == 1 {
                    BS_DEFPUSHBUTTON as u32
                } else {
                    BS_PUSHBUTTON as u32
                },
            &[start + i as u16 * button_step, buttons_y, button_width, 23, id, 0xffff, 0x80],
            label,
            true,
        );
    }
    unsafe {
        DialogBoxIndirectParamW(
            Some(GetModuleHandleW(None).unwrap_or_default().into()),
            words.as_ptr().cast(),
            Some(GetActiveWindow()),
            Some(dialog),
            LPARAM((&raw mut data) as isize),
        );
    }
    (data.result.get(), data.answer.take())
}

pub fn copy_text(text: &str) -> Result<(), String> {
    fn copy(text: &str) -> windows::core::Result<()> {
        unsafe {
            let data: Vec<u16> = text.encode_utf16().chain([0]).collect();
            let bytes = std::mem::size_of_val(data.as_slice());
            OpenClipboard(Some(GetActiveWindow()))?;
            let result = (|| {
                let mem = GlobalAlloc(GMEM_MOVEABLE, bytes)?;
                let dst = GlobalLock(mem) as *mut u16;
                if dst.is_null() {
                    let e = windows::core::Error::from_thread();
                    let _ = GlobalFree(Some(mem));
                    return Err(e);
                }
                dst.copy_from_nonoverlapping(data.as_ptr(), data.len());
                let _ = GlobalUnlock(mem);
                if let Err(e) =
                    EmptyClipboard().and_then(|_| SetClipboardData(13, Some(HANDLE(mem.0))))
                {
                    let _ = GlobalFree(Some(mem));
                    return Err(e);
                }
                Ok(())
            })();
            CloseClipboard()?;
            result
        }
    }
    copy(text).map_err(|e| e.to_string())
}

#[test]
#[ignore = "Windows desktop"]
fn native_edit_dialog_mask_unicode_and_cancel() {
    for (secret, ok, fill, expected) in [
        (false, true, false, Some("初始值")),
        (false, true, true, Some("输入中文Ω")),
        (true, true, false, Some("")),
        (true, true, true, Some("输入中文Ω")),
        (true, false, true, None),
    ] {
        RESPONSE.set(Some((ok, fill)));
        assert_eq!(
            prompt("原生输入测试", "初始值", secret).as_deref(),
            expected
        );
        assert_eq!(MASKED.take(), Some(secret));
    }
}
