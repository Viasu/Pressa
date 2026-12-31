use super::*;
use crate::app::{CATEGORIES, Doc, SORTS};
use pinezip::Preview;
use smooth_compose::Bitmap;
pub const DESK: (f32, f32) = (1152., 752.);
pub const MIN_WORKSPACE: (f32, f32) = (DESK.0, 704.);
pub fn dimensions(state: &State) -> (f32, f32) {
    state.viewport.unwrap_or(if state.page == Page::Home { (W, H) } else { DESK })
}

pub fn home_capacity(state: &State) -> usize {
    (((dimensions(state).1 - 270.) / 45.).floor() as usize).max(1)
}

pub fn field_capacity(state: &State) -> usize {
    (((dimensions(state).1 - 262.) / 49.).floor() as usize).max(1)
}

pub fn tree_capacity(state: &State) -> usize {
    (((dimensions(state).1 - 507.) / 34.).floor() as usize).max(1)
}

pub struct BrowserLayout {
    pub sidebar: Option<Rect>,
    pub inspector: Option<Rect>,
    pub list: Rect,
}

impl BrowserLayout {
    pub fn tile_columns(&self) -> usize {
        ((self.list.w / 150.).floor() as usize).max(4)
    }
}

pub fn browser_layout(state: &State) -> BrowserLayout {
    let (w, h) = dimensions(state);
    let panel_height = h - 242.;
    let sidebar_min = if state.prefs.show_sidebar { 162. } else { 0. };
    let inspector_min = if state.inspector_visible() { 268. } else { 0. };
    let sidebar_extra = if state.prefs.show_sidebar {
        state.prefs.sidebar_width.clamp(sidebar_min, 420.) - sidebar_min
    } else { 0. };
    let inspector_extra = if state.inspector_visible() {
        state.prefs.inspector_width.clamp(inspector_min, 480.) - inspector_min
    } else { 0. };
    let gaps = 12. * (u8::from(state.prefs.show_sidebar) + u8::from(state.inspector_visible())) as f32;
    let available = (w - 44. - gaps - 320. - sidebar_min - inspector_min).max(0.);
    let fraction = (available / (sidebar_extra + inspector_extra).max(1.)).min(1.);
    let sidebar = state.prefs.show_sidebar.then(|| {
        rect(22., 174., sidebar_min + fraction * sidebar_extra, panel_height)
    });
    let inspector = state.inspector_visible().then(|| {
        let width = inspector_min + fraction * inspector_extra;
        rect(w - 22. - width, 174., width, panel_height)
    });
    let left = sidebar.map_or(22., |r| r.right() + 12.);
    let right = inspector.map_or(w - 22., |r| r.x - 12.);
    BrowserLayout { sidebar, inspector, list: rect(left, 174., right - left, panel_height) }
}
pub fn colors(state: &State) -> Palette {
    let p = &state.prefs;
    let accent = if p.follow_system_accent {
        crate::themes::system_accent_color()
    } else {
        p.accent_override
    };
    let mut c = accent.map_or_else(
        || palette(state.dark),
        |[r, g, b]| Palette::new(state.dark, rgb(u32::from_be_bytes([0, r, g, b])), 0.84),
    );
    if let Some([r, g, b]) = p.surface_override {
        let col = rgb(u32::from_be_bytes([0, r, g, b]));
        c.tint = (c.tint.0.mix(col, 0.18), c.tint.1.mix(col, 0.18));
    }
    if p.color_mode.is_high_contrast_active() {
        c.tint = (rgb(0), rgb(0));
        c.dim = Color::WHITE;
        c.faint = Color::WHITE;
        c.text = Color::WHITE;
        c.accent = rgb(0xffed40);
        c.on_accent = rgb(0);
        c.line = Color::WHITE.alpha(0.65);
    }
    c
}

use smooth_compose::{Align, Painter, TextStyle};
use smooth_shapes::color::{Color, Palette, rgb};
use std::path::Path;

pub const W: f32 = 800.;
pub const H: f32 = 540.;
pub type Spots = Vec<(Rect, Action)>;

#[derive(Default, Clone, Copy, PartialEq)]
pub(crate) struct PictureOverlay {
    pub immersive: bool,
    pub pin_top: bool,
    pub pin_bottom: bool,
    pub top: bool,
    pub bottom: bool,
    pub side: Option<Action>,
    pub hover: Option<Action>,
}

pub(crate) fn picture_chrome(
    p: &mut Painter,
    c: Palette,
    bounds: Rect,
    title: &str,
    zoom: f32,
    bars: PictureOverlay,
    font_scale: f32,
) -> Spots {
    let w = bounds.w;
    let mut ui = Ui {
        p,
        c,
        font_scale,
        spots: vec![],
        labels: vec![],
    };
    if !bars.immersive {
        ui.p.fill_gradient(
            bounds,
            0.,
            &[(0., c.tint.0.alpha(1.)), (1., c.tint.1.alpha(1.))],
            false,
        );
        let body = bounds.inset(14., 60.);
        ui.p.fill(body, 16., c.well);
        ui.p.stroke(body, 16., 1., c.line);
    }
    if !bars.immersive || bars.top {
        if bars.immersive {
            ui.p.fill(rect(8., 6., w - 16., 48.), 16., c.tint.0.alpha(0.96));
        }
        let logo = rect(20., 14., 32., 32.);
        crate::logo::draw(ui.p, logo, c, 0.);
        let caption = rect(65., 9., w - 205., 42.);
        ui.p.clip(caption);
        ui.text(title, caption, 16., 600, c.text);
        ui.p.unclip();
        ui.pin(rect(w - 130., 12., 36., 36.), Action::PinTop, bars.pin_top);
        ui.glyph(
            rect(w - 90., 12., 36., 36.),
            Action::Min,
            '\u{e921}',
            crate::language::tr("最小化"),
        );
        ui.glyph(
            rect(w - 50., 12., 36., 36.),
            Action::Close,
            '\u{e8bb}',
            crate::language::tr("关闭"),
        );
    }
    if !bars.immersive || bars.bottom {
        let y = bounds.h - 48.;
        let step = ((w - 116.) / 6.).clamp(36., 52.);
        let x = (w - 6. * step - 92.) / 2.;
        if bars.immersive {
            ui.p.fill(
                rect(x - 6., y - 6., w - 2. * x + 12., 48.),
                16.,
                c.tint.1.alpha(0.96),
            );
        }
        for (offset, action, icon, label) in [
            (0., Action::Previous, '\u{e76b}', crate::language::tr("上一张")),
            (step, Action::Next, '\u{e76c}', crate::language::tr("下一张")),
            (2. * step, Action::Zoom(-1), '\u{e71f}', crate::language::tr("缩小")),
            (3. * step + 92., Action::Zoom(1), '\u{e8a3}', crate::language::tr("放大")),
            (4. * step + 92., Action::Copy, '\u{e8c8}', crate::language::tr("复制图片信息")),
        ] {
            let button = rect(x + offset + (step - 36.) / 2., y, 36., 36.);
            ui.p.fill(button, 11., c.track);
            ui.glyph(button, action, icon, label);
        }
        let fit = rect(x + 3. * step, y, 92., 36.);
        ui.pin(
            rect(w - x - step / 2. - 18., y, 36., 36.),
            Action::PinBottom,
            bars.pin_bottom,
        );
        ui.tab(
            fit,
            Action::Reset,
            &crate::language::localized_format!("{:.0}% · 适应", "{:.0}% · Fit", zoom * 100.),
            true,
        );
    }
    if let Some(action) = bars.side {
        let (x, icon, label) = if action == Action::Previous {
            (16., '\u{e76b}', crate::language::tr("上一张"))
        } else {
            (w - 60., '\u{e76c}', crate::language::tr("下一张"))
        };
        let r = rect(x, bounds.cy() - 22., 44., 44.);
        ui.p.fill(r, 14., c.tint.0.alpha(0.94));
        ui.glyph(r, action, icon, label);
    }
    if let Some((r, _)) = ui.spots.iter().find(|(_, a)| Some(*a) == bars.hover) {
        ui.p.fill(*r, 11., c.accent.alpha(0.15));
    }
    ui.spots
}

pub fn palette(dark: bool) -> Palette {
    Palette::new(dark, rgb(if dark { 0x79ebcd } else { 0x007960 }), 0.78)
}
pub fn size(n: u64) -> String {
    let mut v = n as f64;
    for unit in ["B", "KB", "MB", "GB", "TB"] {
        if v < 1024. {
            return if unit == "B" {
                format!("{n} B")
            } else {
                format!("{v:.1} {unit}")
            };
        }
        v /= 1024.;
    }
    format!("{v:.1} PB")
}
pub fn name(p: &Path) -> String {
    p.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

struct Ui<'a, 'b> {
    p: &'a mut Painter<'b>,
    c: Palette,
    font_scale: f32,
    spots: Spots,
    labels: Vec<(Rect, String, Option<usize>)>,
}
impl Ui<'_, '_> {
    fn pin(&mut self, r: Rect, action: Action, pinned: bool) {
        let (fill, ink, icon, label) = if pinned {
            (
                self.c.accent.alpha(0.18),
                self.c.accent,
                '\u{e77a}',
                crate::language::tr("取消固定"),
            )
        } else {
            (self.c.track, self.c.text, '\u{e718}', crate::language::tr("固定"))
        };
        self.p.fill(r, 11., fill);
        self.p.icon(icon, r, 16., ink);
        self.hit(
            r,
            action,
            format!(
                "{label}{}",
                if action == Action::PinTop {
                    crate::language::tr("上栏")
                } else {
                    crate::language::tr("下栏")
                }
            ),
        );
    }
    fn text(&self, s: &str, r: Rect, size: f32, weight: u16, color: Color) {
        self.p.text(
            s,
            r,
            TextStyle {
                size: size * self.font_scale,
                weight,
                color,
                align: Align::Left,
                wrap: false,
            },
        );
    }
    fn fitted_caption_size(&self, text: &str, width: f32, weight: u16) -> f32 {
        let size = 14. * self.font_scale;
        let measured = self.p.measure(text, size, weight);
        if measured > width && width > 0. {
            (size * width / measured).max(11.)
        } else {
            size
        }
    }
    fn button(&mut self, a: Action, r: Rect, g: char, s: &str, primary: bool) {
        let c = &self.c;
        let ink = if primary { c.on_accent } else { c.text };
        if !s.is_empty() {
            self.p
                .fill(r, 11., if primary { c.accent } else { c.track });
        }
        let x = if s.is_empty() { r.x } else { r.x + 11. };
        self.p.icon(
            g,
            rect(x, r.y, if s.is_empty() { r.w } else { 26. }, r.h),
            16.,
            ink,
        );
        let caption_width = (r.w - 46.).max(1.);
        if !s.is_empty() {
            self.p.text(
                s,
                rect(x + 31., r.y, caption_width, r.h),
                TextStyle {
                    size: self.fitted_caption_size(s, caption_width, 600),
                    weight: 600,
                    color: ink,
                    align: Align::Left,
                    wrap: false,
                },
            );
        }
        self.hit(
            r,
            a,
            if s.is_empty() {
                match a {
                    Action::Theme if c.dark => crate::language::tr("切换到浅色模式"),
                    Action::Theme => crate::language::tr("切换到深色模式"),
                    Action::Close => crate::language::tr("关闭"),
                    Action::Min => crate::language::tr("最小化"),
                    Action::Home => crate::language::tr("返回首页"),
                    Action::Open => crate::language::tr("选择压缩包"),
                    Action::Page(true) => crate::language::tr("下一页"),
                    Action::Page(false) => crate::language::tr("上一页"),
                    Action::Advanced(Page::Settings) => crate::language::tr("设置"),
                    _ => crate::language::tr("操作"),
                }
            } else {
                s
            },
        );
    }
    fn home(&mut self, state: &State) {
        let (w, h) = dimensions(state);
        let extra_w = w - W;
        let extra_h = h - H;
        let art_x = extra_w * 0.75;
        let center_y = extra_h * 0.5;
        let p = &*self.p;
        let c = &self.c;
        let hero = rect(26., 72., w - 52., 230. + extra_h);
        p.fill_gradient(hero, 20., &[(0., c.card), (1., c.accent.alpha(0.18))], true);
        p.stroke(hero, 20., 1., c.line);
        self.text(crate::language::tr("打开压缩包"), rect(60., 100. + center_y, 380. + extra_w * 0.5, 48.), 31., 650, c.text);
        self.text(
            crate::language::tr("将压缩包拖到窗口，或从电脑中选择"),
            rect(61., 151. + center_y, 400. + extra_w * 0.5, 30.),
            15.,
            400,
            c.dim,
        );
        // Layered archive with individually lit zipper teeth.
        for (i, (top, bot)) in [
            (0x38b9bb, 0x12608a),
            (0x66e1cf, 0x0e929c),
            (0xb3ffe2, 0x49d6b0),
        ]
        .into_iter()
        .enumerate()
        {
            let y = 180. + center_y - i as f32 * 31.;
            let r = rect(525. + art_x, y, 158., 70.);
            p.fill(r.offset(0., 7.), 19., rgb(0x022734).alpha(0.20));
            p.fill_gradient(r, 19., &[(0., rgb(top)), (1., rgb(bot))], false);
            p.stroke(r, 19., 1., Color::WHITE.alpha(0.48));
        }
        p.fill(rect(583. + art_x, 118. + center_y, 42., 132.), 3., rgb(0x083a41).alpha(0.84));
        for i in 0..16 {
            p.fill(
                rect(592. + art_x + (i % 2) as f32 * 10., 123. + center_y + i as f32 * 7.7, 14., 4.),
                2.,
                rgb(0xb0efe7),
            );
        }
        p.fill(rect(587. + art_x, 146. + center_y, 34., 45.), 10., rgb(0x103f48));
        p.fill_gradient(
            rect(589. + art_x, 144. + center_y, 30., 42.),
            9.,
            &[(0., Color::WHITE), (1., rgb(0xa1cbd0))],
            false,
        );
        p.fill(rect(596. + art_x, 166. + center_y, 16., 12.), 4., rgb(0x215562));
        for (x, y, s) in [(483., 151., 22.), (708., 219., 16.), (684., 103., 11.)] {
            let t = s / 2.;
            for i in 0..s as i32 {
                let dy = ((i as f32 + 0.5 - t) / t).abs();
                let half = t * (1. - dy.sqrt()).powi(2) + 0.65;
                p.fill(
                    rect(x + art_x + t - half, y + center_y + i as f32, 2. * half, 1.1),
                    0.,
                    c.accent,
                );
            }
        }
        self.button(
            Action::Open,
            rect(60., 211. + center_y, 140., 46.),
            '\u{e8e5}',
            crate::language::tr("选择压缩包"),
            true,
        );
        let c = &self.c;
        self.text(crate::language::tr("新建 ZIP"), rect(28., 316. + extra_h, 250., 44.), 17., 600, c.text);
        self.button(
            Action::Advanced(Page::Create),
            rect(w - 170., 320. + extra_h, 144., 36.),
            '\u{e710}',
            crate::language::tr("更多压缩选项"),
            false,
        );
        let c = &self.c;
        let p = &*self.p;
        for (i, (g, label, hint)) in [
            ('\u{e8a5}', crate::language::tr("压缩文件"), crate::language::tr("选择单个文件")),
            ('\u{e8b7}', crate::language::tr("压缩文件夹"), crate::language::tr("保留子目录结构")),
        ]
        .into_iter()
        .enumerate()
        {
            let card_width = (w - 68.) / 2.;
            let r = rect(26. + i as f32 * (card_width + 16.), 367. + extra_h, card_width, 99.);
            p.fill(r, 16., c.card);
            p.stroke(r, 16., 1., c.line);
            p.fill(rect(r.x + 20., r.y + 25., 48., 48.), 13., c.accent.alpha(0.12));
            p.icon(g, rect(r.x + 20., r.y + 25., 48., 48.), 22., c.accent);
            self.text(label, rect(r.x + 86., r.y + 19., r.w - 156., 32.), 17., 600, c.text);
            self.text(hint, rect(r.x + 86., r.y + 50., r.w - 156., 24.), 13., 400, c.dim);
            p.icon('\u{e76c}', rect(r.right() - 48., r.y, 38., r.h), 13., c.dim);
            self.labels.push((r, label.into(), Some(self.spots.len())));
            self.spots.push((r, Action::Pack(i == 1)));
        }
    }
    fn archive(&mut self, doc: &Doc, state: &State) {
        let (w, h) = dimensions(state);
        let extra_w = w - W;
        let extra_h = h - H;
        let cap = home_capacity(state);
        let start = state.start;
        self.button(
            Action::Home,
            rect(24., 85., 36., 36.),
            '\u{e72b}',
            "",
            false,
        );
        self.text(
            &name(&doc.path),
            rect(72., 77., 398. + extra_w, 36.),
            22.,
            600,
            self.c.text,
        );
        self.text(
            &crate::language::localized_format!(
                "{}    ·    {} 项    ·    展开后 {}", "{}    ·    {} entries    ·    Uncompressed {}",
                doc.format,
                doc.items.len(),
                size(doc.total)
            ),
            rect(73., 112., 400. + extra_w, 24.),
            13.,
            400,
            self.c.dim,
        );
        self.button(
            Action::Open,
            rect(481. + extra_w, 87., 40., 40.),
            '\u{e8e5}',
            "",
            false,
        );
        self.button(
            Action::Check,
            rect(532. + extra_w, 87., 92., 40.),
            '\u{e73e}',
            crate::language::tr("测试"),
            false,
        );
        self.button(
            Action::Extract,
            rect(636. + extra_w, 87., 138., 40.),
            '\u{e896}',
            crate::language::tr("全部解压"),
            true,
        );
        let c = &self.c;
        let p = &*self.p;
        p.fill(rect(26., 156., w - 52., h - 220.), 17., c.well);
        for (x, s) in [(48., crate::language::tr("文件路径")), (535. + extra_w, crate::language::tr("大小")), (662. + extra_w, crate::language::tr("编码"))] {
            self.text(s, rect(x, 160., 100., 38.), 13., 500, c.dim);
        }
        if doc.items.is_empty() {
            self.text(crate::language::tr("压缩包为空"), rect(w / 2. - 47., 288. + extra_h / 2., 200., 40.), 16., 400, c.dim);
        }
        for (i, item) in doc.items.iter().skip(start).take(cap).enumerate() {
            let index = start + i;
            let y = 200. + i as f32 * 45.;
            if state.selected.contains(&index) {
                p.fill(rect(34., y, w - 68., 45.), 9., c.accent.alpha(0.16));
            }
            self.labels.push((
                rect(34., y, w - 68., 45.),
                format!(
                    "{} {}，{}，{}",
                    if item.dir { crate::language::tr("打开目录") } else { crate::language::tr("选中") },
                    item.name,
                    size(item.size),
                    item.enc
                ),
                Some(self.spots.len()),
            ));
            self.spots
                .push((rect(34., y, w - 68., 45.), Action::HomeRow(index)));
            p.fill(rect(46., y, w - 92., 1.), 0., c.line);
            p.icon(
                if item.dir { '\u{e8b7}' } else { '\u{e8a5}' },
                rect(44., y, 26., 45.),
                17.,
                if item.dir { c.accent } else { c.dim },
            );
            self.text(&item.name, rect(82., y, 430. + extra_w, 45.), 14., 450, c.text);
            self.text(&size(item.size), rect(535. + extra_w, y, 116., 45.), 14., 400, c.dim);
            self.text(item.enc, rect(662. + extra_w, y, 94., 45.), 13., 400, c.dim);
        }
        let n = doc.items.len();
        if n > cap || start > 0 {
            self.text(
                &format!("{} – {} / {}", start + 1, (start + cap).min(n), n),
                rect(w - 256., h - 54., 155., 40.),
                13.,
                500,
                c.dim,
            );
            if start > 0 {
                self.button(
                    Action::Page(false),
                    rect(w - 100., h - 51., 34., 34.),
                    '\u{e70e}',
                    "",
                    false,
                );
            }
            if start + cap < n {
                self.button(
                    Action::Page(true),
                    rect(w - 61., h - 51., 34., 34.),
                    '\u{e70d}',
                    "",
                    false,
                );
            }
        }
    }
}
#[cfg(test)]
pub fn draw(p: &mut Painter, state: &State, s: f32) -> (Spots, Vec<uia::Node>) {
    let result = content(p, state, s);
    crate::logo::draw(p, logo_bounds(state.page), colors(state), 0.);
    result
}
pub fn logo_bounds(page: Page) -> Rect {
    if page == Page::Home {
        rect(27., 20., 32., 32.)
    } else {
        rect(21., 16., 34., 34.)
    }
}
pub(crate) fn toolbar_tip(
    state: &State,
    spots: &Spots,
    hover: Option<(f32, f32)>,
) -> Option<(Rect, &'static str)> {
    let (x, y) = hover?;
    if state.file_menu.is_some() || state.encoding_menu.is_some() || y >= 160. {
        return None;
    }
    let (r, action) = spots.iter().find(|(r, _)| r.contains(x, y))?;
    let label = match action {
        Action::Theme if state.dark => crate::language::tr("切换到浅色模式"),
        Action::Theme => crate::language::tr("切换到深色模式"),
        Action::Min => crate::language::tr("最小化"),
        Action::Close if r.y < 60. => crate::language::tr("关闭"),
        Action::WindowScale(0) if state.prefs.window_maximized => crate::language::tr("还原窗口"),
        Action::WindowScale(0) => crate::language::tr("适应屏幕"),
        Action::Home => crate::language::tr("返回首页"),
        Action::Grid => crate::language::tr("切换缩略图"),
        Action::Sidebar => crate::language::tr("侧边栏"),
        Action::Inspector => crate::language::tr("预览面板"),
        Action::Back => crate::language::tr("后退"),
        Action::Forward => crate::language::tr("前进"),
        Action::Up => crate::language::tr("上一级"),
        Action::Reload => crate::language::tr("刷新"),
        Action::Clear => crate::language::tr("清除筛选"),
        Action::Advanced(Page::Settings) if state.page == Page::Home => crate::language::tr("设置"),
        _ => return None,
    };
    Some((*r, label))
}

pub(crate) fn paint_toolbar_tip(p: &mut Painter, state: &State, spots: &Spots, hover: Option<(f32, f32)>) {
    let Some((anchor, label)) = toolbar_tip(state, spots, hover) else { return };
    let c = colors(state);
    let width = (label.chars().count() as f32 * 13. * state.prefs.font_scale + 22.).max(84.);
    let (canvas, _) = dimensions(state);
    let r = rect((anchor.cx() - width / 2.).clamp(6., (canvas - width - 6.).max(6.)), anchor.bottom() + 5., width, 28.);
    p.fill(r, 7., c.tint.0.alpha(1.));
    p.stroke(r, 7., 1., c.line);
    p.text(label, r, TextStyle {
        size: 13. * state.prefs.font_scale,
        color: c.text,
        weight: 500,
        align: Align::Center,
        wrap: false,
    });
}

pub fn content(p: &mut Painter, state: &State, s: f32) -> (Spots, Vec<uia::Node>) {
    let mut u = Ui {
        p,
        c: colors(state),
        font_scale: state.prefs.font_scale,
        labels: vec![],
        spots: vec![],
    };
    if state.page != Page::Home {
        u.workspace(state);
        if let Some(menu) = state.encoding_menu {
            u.encoding_menu(menu, state);
        }
        u.file_menu(state);
        return u.finish(s);
    }
    let (w, h) = dimensions(state);
    let extra_w = w - W;
    let extra_h = h - H;
    if !crate::logo::draw_wordmark(&*u.p, rect(71., 15., 150., 42.), u.c.text, true, u.font_scale) { u.text("Pressa", rect(71., 15., 150., 42.), 20., 650, u.c.text); }
    if !state.busy {
        u.button(
            Action::Advanced(Page::Commands),
            rect(321. + extra_w, 16., 116., 38.),
            '\u{e721}',
            crate::language::tr("全部命令"),
            false,
        );
        u.button(
            Action::Advanced(Page::Browse),
            rect(449. + extra_w, 16., 131., 38.),
            '\u{e8a9}',
            crate::language::tr("高级工作区"),
            false,
        );
        u.button(
            Action::Advanced(Page::Settings),
            rect(588. + extra_w, 16., 38., 38.),
            '\u{e713}',
            "",
            false,
        );
    }
    for (x, a, g) in [
        (
            634.,
            Action::Theme,
            if state.dark { '\u{e706}' } else { '\u{e708}' },
        ),
        (692., Action::Min, '\u{e921}'),
        (738., Action::Close, '\u{e8bb}'),
    ] {
        u.button(a, rect(x + extra_w, 16., 38., 38.), g, "", false);
    }
    u.hit(
        rect(23., 16., 40., 40.),
        Action::EnterWorkspace,
        crate::language::tr("Pressa Logo，进入高级工作区"),
    );
    if let Some(doc) = &state.doc {
        u.archive(doc, state);
        if !state.busy && state.metadata_file().is_some() {
            u.tab(
                rect(350., 489. + extra_h, 78., 34.),
                Action::PreviewSelected,
                crate::language::tr("预览"),
                true,
            );
            u.tab(
                rect(437., 489. + extra_h, 88., 34.),
                Action::Metadata(true),
                crate::language::tr("元数据"),
                false,
            );
        }
    } else {
        u.home(state)
    }
    u.p.circle(
        34.,
        h - 34.,
        4.,
        if state.busy {
            u.c.warn
        } else if state.failed {
            u.c.bad
        } else {
            u.c.good
        },
    );
    u.text(
        if state.paused == Some(true) {
            crate::language::tr("已请求暂停")
        } else {
            &state.message
        },
        rect(
            49.,
            h - 54.,
            if state.busy {
                220.
            } else if state.metadata_file().is_some() {
                288.
            } else if state.doc.is_some() {
                480.
            } else {
                w - 80.
            },
            40.,
        ),
        13.,
        450,
        u.c.dim,
    );
    if state.busy {
        u.disable_busy();
        if let Some(paused) = state.paused {
            u.button(
                Action::Pause,
                rect(285., 489. + extra_h, 100., 34.),
                if paused { '\u{e768}' } else { '\u{e769}' },
                if paused { crate::language::tr("继续") } else { crate::language::tr("暂停") },
                false,
            );
        }
        u.button(
            Action::Cancel,
            rect(395., 489. + extra_h, 100., 34.),
            '\u{e711}',
            crate::language::tr("取消"),
            false,
        );
    }
    u.info(rect(49., h - 54., 340., 40.), state.message.clone());
    u.file_menu(state);
    u.finish(s)
}

impl Ui<'_, '_> {
    fn file_menu(&mut self, state: &State) {
        let Some(menu) = &state.file_menu else { return };
        let Some(entry) = state.e.list.get(menu.index) else {
            return;
        };
        let (w, h) = dimensions(state);
        let width = 252.;
        let row_height = 32.;
        let height = 45. + row_height * menu.items.len() as f32;
        let x = menu.anchor.0.clamp(8., w - width - 8.);
        let y = if menu.anchor.1 + height + 8. <= h {
            menu.anchor.1
        } else {
            menu.anchor.1 - height
        }
        .clamp(68., h - height - 8.);
        let panel = rect(x, y, width, height);
        self.spots.clear();
        self.labels.clear();
        self.p.fill(panel, 16., self.c.tint.0.alpha(1.));
        self.p.stroke(panel, 16., 1., self.c.rim);
        self.label(
            rect(x + 14., y + 4., width - 28., 31.),
            name(std::path::Path::new(&entry.name)).as_str(),
            13.,
            self.c.dim,
        );
        for (i, &(label, _)) in menu.items.iter().enumerate() {
            let row = rect(
                x + 7.,
                y + 37. + i as f32 * row_height,
                width - 14.,
                row_height,
            );
            self.text(label, row.inset(8., 0.), 14., 500, self.c.text);
            self.hit(row, Action::FileMenuChoice(i), label);
        }
    }

    fn encoding_menu(&mut self, menu: crate::app::EncodingMenu, state: &State) {
        let (w, h) = dimensions(state);
        let anchored = state.page == Page::Browse;
        self.labels.clear();
        self.spots.clear();
        let row_h = 34.;
        let height = row_h * pinezip::MODES.len() as f32 + 16.;
        let x = if anchored { w - 202. } else { (w - 180.) / 2. };
        let y = if anchored {
            h - 57. - height
        } else {
            (h - height) / 2.
        };
        let panel = rect(x, y, 180., height);
        self.p.fill(panel, 16., self.c.tint.0.alpha(1.));
        self.p.stroke(panel, 16., 1., self.c.rim);
        for (index, mode) in pinezip::MODES.iter().enumerate() {
            let row = rect(x + 8., y + 8. + index as f32 * row_h, 164., row_h);
            let current = index == menu.selected;
            if current {
                self.p.fill(row, 11., self.c.accent.alpha(0.18));
                self.p.icon(
                    '\u{e73e}',
                    rect(row.x + 126., row.y, 32., row.h),
                    14.,
                    self.c.accent,
                );
            }
            self.text(
                mode,
                rect(row.x + 12., row.y, 108., row.h),
                14.,
                550,
                self.c.text,
            );
            self.hit(
                row,
                Action::ChooseEncoding(index),
                if current {
                    crate::language::localized_format!("{mode}，当前编码", "{mode}, current encoding")
                } else {
                    (*mode).into()
                },
            );
        }
        if anchored {
            self.hit(
                rect(w - 124., h - 50., 102., 35.),
                Action::DismissEncoding,
                crate::language::tr("关闭编码选项"),
            );
        }
    }

    fn hit(&mut self, r: Rect, a: Action, label: impl Into<String>) {
        self.labels.push((r, label.into(), Some(self.spots.len())));
        self.spots.push((r, a));
    }
    fn info(&mut self, r: Rect, label: impl Into<String>) {
        self.labels.push((r, label.into(), None));
    }
    fn finish(self, s: f32) -> (Spots, Vec<uia::Node>) {
        let nodes = self
            .labels
            .into_iter()
            .map(|(r, name, index)| uia::Node {
                name,
                index,
                rect: windows::Win32::Foundation::RECT {
                    left: (r.x * s).round() as i32,
                    top: (r.y * s).round() as i32,
                    right: (r.right() * s).round() as i32,
                    bottom: (r.bottom() * s).round() as i32,
                },
            })
            .collect();
        (self.spots, nodes)
    }
    fn disable_busy(&mut self) {
        let old = std::mem::take(&mut self.spots);
        self.labels.retain_mut(|(_, _, i)| {
            if let Some(idx) = i {
                let spot = old[*idx];
                if !matches!(
                    spot.1,
                    Action::Min
                        | Action::Theme
                        | Action::Close
                        | Action::Page(_)
                        | Action::Advanced(Page::Tasks)
                ) {
                    return false;
                }
                *idx = self.spots.len();
                self.spots.push(spot);
            }
            true
        });
    }
    fn label(&mut self, r: Rect, s: &str, size: f32, c: Color) {
        self.text(s, r, size, 450, c);
        self.info(r, s);
    }
    fn tab(&mut self, r: Rect, a: Action, s: &str, active: bool) {
        if active {
            self.p.fill(r, 9., self.c.accent.alpha(0.15));
        }
        self.p.text(
            s,
            r,
            TextStyle {
                size: self.fitted_caption_size(s, r.w - 10., 550),
                weight: 550,
                color: if active { self.c.accent } else { self.c.text },
                align: Align::Center,
                wrap: false,
            },
        );
        self.hit(r, a, s);
    }
    fn glyph(&mut self, r: Rect, a: Action, g: char, title: &str) {
        self.p.icon(g, r, 16., self.c.text);
        self.hit(r, a, title);
    }
    fn workspace(&mut self, s: &State) {
        let (w, h) = dimensions(s);
        let dx = w - DESK.0;
        let dy = h - DESK.1;
        let t = self.c.text;
        self.hit(rect(18., 12., 40., 42.), Action::Home, crate::language::tr("返回首页"));
        if !crate::logo::draw_wordmark(&*self.p, rect(66., 11., 102., 43.), t, false, self.font_scale) { self.text("Pressa", rect(66., 11., 102., 43.), 21., 650, t); }
        let title = if s.e.path.as_os_str().is_empty() {
            crate::language::tr("高级工作区").to_owned()
        } else {
            name(&s.e.path)
        };
        self.label(rect(172., 13., 363. + dx, 40.), &title, 14., self.c.dim);
        for (i, (page, text)) in [
            (Page::Browse, crate::language::tr("归档")),
            (Page::Tools, crate::language::tr("工具箱")),
            (Page::Tasks, crate::language::tr("任务")),
            (Page::Settings, crate::language::tr("设置")),
        ]
        .into_iter()
        .enumerate()
        {
            self.tab(
                rect(550. + dx + i as f32 * 74., 15., 72., 36.),
                Action::Advanced(page),
                text,
                s.page == page,
            );
        }
        self.button(
            Action::Advanced(Page::Commands),
            rect(857. + dx, 15., 116., 36.),
            '\u{e721}',
            crate::language::tr("全部命令"),
            false,
        );
        self.button(
            Action::Theme,
            rect(977. + dx, 15., 36., 36.),
            if s.dark { '\u{e706}' } else { '\u{e708}' },
            "",
            false,
        );
        self.button(
            Action::Min,
            rect(1016. + dx, 15., 36., 36.),
            '\u{e921}',
            "",
            false,
        );
        self.glyph(
            rect(1054. + dx, 15., 36., 36.),
            Action::WindowScale(0),
            if s.prefs.window_maximized {
                '\u{e923}'
            } else {
                '\u{e922}'
            },
            if s.prefs.window_maximized {
                crate::language::tr("还原窗口")
            } else {
                crate::language::tr("适应屏幕")
            },
        );
        self.button(
            Action::Close,
            rect(1092. + dx, 15., 38., 36.),
            '\u{e8bb}',
            "",
            false,
        );
        match s.page {
            Page::Browse => self.browser(s),
            Page::Tasks => self.tasks(s),
            Page::Viewer => {
                self.glyph(rect(22., 76., 42., 38.), Action::Back, '\u{e72b}', crate::language::tr("返回"));
                self.preview(s, rect(24., 123., w - 48., h - 199.), true);
                if matches!(s.e.preview, Some(Preview::Picture { .. })) {
                    for (i, (a, l)) in [
                        (Action::Previous, crate::language::tr("上一张")),
                        (Action::Next, crate::language::tr("下一张")),
                        (Action::Zoom(-1), crate::language::tr("缩小")),
                        (Action::Zoom(1), crate::language::tr("放大")),
                        (Action::Reset, crate::language::tr("适应窗口")),
                        (Action::Copy, crate::language::tr("复制")),
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        self.tab(rect(338. + i as f32 * 84., 75., 82., 36.), a, l, false);
                    }
                } else if matches!(s.e.preview, Some(Preview::Text(_))) {
                    self.tab(rect(758., 75., 82., 36.), Action::Copy, crate::language::tr("复制"), false);
                }
            }
            _ => self.fields(s),
        }
        let footer = rect(24., 701. + dy, if s.busy { 776. } else { 820. } + dx, 38.);
        self.p.circle(
            29.,
            720. + dy,
            4.,
            if s.failed {
                self.c.bad
            } else if s.busy {
                self.c.warn
            } else {
                self.c.good
            },
        );
        self.label(footer.inset(17., 0.), &s.message, 13., self.c.dim);
        if s.busy {
            if let Some(p) = &s.e.progress {
                self.p.fill(
                    rect(24., h - 57., (w - 48.) * p.fraction.clamp(0., 1.), 3.),
                    1.5,
                    self.c.accent,
                );
            }
            if let Some(paused) = s.paused {
                self.button(
                    Action::Pause,
                    rect(922. + dx, 701. + dy, 96., 36.),
                    if paused { '\u{e768}' } else { '\u{e769}' },
                    if paused { crate::language::tr("继续") } else { crate::language::tr("暂停") },
                    false,
                );
            }
            self.button(
                Action::Cancel,
                rect(1027. + dx, 701. + dy, 100., 36.),
                '\u{e711}',
                crate::language::tr("取消"),
                false,
            );
        } else if s.page == Page::Browse {
            self.tab(
                rect(939. + dx, 702. + dy, 84., 35.),
                Action::Density,
                s.prefs.density.label(),
                false,
            );
            self.tab(
                rect(1028. + dx, 702. + dy, 102., 35.),
                Action::Encoding,
                pinezip::MODES[s.e.mode],
                false,
            );
        }
    }
    fn fields(&mut self, s: &State) {
        let (w, h) = dimensions(s);
        let dx = w - DESK.0;
        let cap = field_capacity(s);
        let settings = s.page == Page::Settings;
        let formats = settings && s.options.formats_open();
        let title = match s.page {
            Page::Settings if formats => crate::language::tr("支持的归档格式"),
            Page::Settings => crate::language::tr("设置"),
            Page::Tools => crate::language::tr("工具箱"),
            Page::Edit => crate::language::tr("编辑 ZIP"),
            Page::Create => crate::language::tr("创建压缩包"),
            Page::Extract => crate::language::tr("解压选项"),
            Page::History => crate::language::tr("最近打开"),
            _ => crate::language::tr("全部命令"),
        };
        if settings {
            if formats {
                self.button(
                    Action::Back,
                    rect(923. + dx, 79., 140., 42.),
                    '\u{e72b}',
                    crate::language::tr("返回关于"),
                    false,
                );
            }
            self.glyph(
                rect(1074. + dx, 79., 42., 42.),
                if formats {
                    Action::Advanced(Page::Browse)
                } else {
                    Action::Back
                },
                '\u{e8bb}',
                crate::language::tr("关闭设置"),
            );
        } else {
            self.glyph(rect(29., 81., 40., 40.), Action::Back, '\u{e72b}', crate::language::tr("返回"));
        }
        self.label(
            rect(if settings { 46. } else { 84. }, 71., 325., 58.),
            title,
            25.,
            self.c.text,
        );
        let rows = s.fields();
        if s.form().is_some() {
            self.button(
                Action::Submit,
                rect(961. + dx, 79., 154., 42.),
                '\u{e73e}',
                if s.page == Page::Create {
                    crate::language::tr("开始压缩")
                } else {
                    crate::language::tr("开始解压")
                },
                true,
            );
        } else if s.page == Page::Commands {
            self.button(
                Action::Search,
                rect(731. + dx, 79., 384., 42.),
                '\u{e721}',
                if s.commands.is_empty() {
                    crate::language::tr("搜索命令")
                } else {
                    &s.commands
                },
                false,
            );
        } else if s.page == Page::History {
            self.button(
                Action::Clear,
                rect(968. + dx, 79., 146., 42.),
                '\u{e74d}',
                crate::language::tr("清空记录"),
                false,
            );
        }
        let overview = settings && s.options.settings_overview();
        let inset = if settings { 195. } else { 0. };
        let start = if overview {
            0
        } else {
            s.panel.min(rows.len().saturating_sub(cap))
        };
        if settings {
            self.p.fill(rect(30., 142., 182., (h - 256.).max(488.)), 18., self.c.card);
            for (i, (name, active)) in s.options.group_tabs().enumerate() {
                let action = if overview {
                    Action::Option(i + 1)
                } else {
                    Action::SettingsGroup(i)
                };
                self.tab(
                    rect(40., 154. + 53. * i as f32, 162., 47.),
                    action,
                    name,
                    active,
                );
            }
        }
        self.p.fill(
            rect(30. + inset, 142., w - 60. - inset, h - 256.),
            18.,
            self.c.card,
        );
        if rows.is_empty() {
            self.label(rect(69., 177., 400., 45.), crate::language::tr("暂无内容"), 16., self.c.dim);
        }
        let group_count = s.options.group_tabs().count();
        for (slot, (n, (label, value))) in rows
            .iter()
            .enumerate()
            .filter(|(n, _)| !overview || *n == 0 || *n > group_count)
            .skip(start)
            .take(cap)
            .enumerate()
        {
            let y = 146. + slot as f32 * 49.;
            if slot > 0 {
                self.p
                    .fill(rect(57. + inset, y, 1038. + dx - inset, 1.), 0., self.c.line);
            }
            let label_width = if settings { 265. } else { 331. } + dx * 0.25;
            let value_x = 74. + inset + label_width;
            let value_rect = rect(value_x, y, 1052. + dx - value_x, 49.);
            self.text(
                label,
                rect(60. + inset, y, label_width, 49.),
                15.,
                550,
                self.c.text,
            );
            self.text(value, value_rect, 14., 400, self.c.dim);
            let r = rect(37. + inset, y, 1078. + dx - inset, 48.);
            if formats {
                self.info(rect(60. + inset, y, label_width, 49.), label);
            } else {
                self.p
                    .icon('\u{e76c}', rect(1064. + dx, y, 38., 49.), 12., self.c.faint);
                let cmd = if s.page == Page::History {
                    Action::Recent(n)
                } else {
                    Action::Option(n)
                };
                self.hit(r, cmd, label);
            }
            if !value.is_empty() {
                self.info(value_rect, value);
            }
        }
        if !overview {
            self.pager(start, cap, rows.len(), h - 92., dx);
        }
    }
    fn pager(&mut self, offset: usize, cap: usize, len: usize, y: f32, dx: f32) {
        let line = format!(
            "{} – {}  /  {}",
            (offset + 1).min(len),
            (offset + cap).min(len),
            len
        );
        self.label(rect(807. + dx, y - 16., 202., 34.), &line, 13., self.c.dim);
        if offset > 0 {
            self.glyph(
                rect(1028. + dx, y - 16., 43., 34.),
                Action::Page(false),
                '\u{e70e}',
                crate::language::tr("上一页"),
            );
        }
        if offset + cap < len {
            self.glyph(
                rect(1075. + dx, y - 16., 43., 34.),
                Action::Page(true),
                '\u{e70d}',
                crate::language::tr("下一页"),
            );
        }
    }
    fn browser(&mut self, s: &State) {
        let (w, h) = dimensions(s);
        let dx = w - DESK.0;
        let dy = h - DESK.1;
        let loaded = s.doc.is_some();
        self.button(
            Action::Advanced(Page::Create),
            rect(23., 69., 94., 40.),
            '\u{e710}',
            crate::language::tr("新建"),
            true,
        );
        self.button(
            Action::Open,
            rect(126., 69., 92., 40.),
            '\u{e8e5}',
            crate::language::tr("打开"),
            false,
        );
        if loaded {
            self.button(
                Action::Extract,
                rect(230., 69., 128., 40.),
                '\u{e896}',
                crate::language::tr("解压全部"),
                false,
            );
            self.button(
                Action::ExtractSelected,
                rect(366., 69., 152., 40.),
                '\u{e8b7}',
                crate::language::tr("解压所选"),
                false,
            );
            self.button(
                Action::Check,
                rect(526., 69., 74., 40.),
                '\u{e73e}',
                crate::language::tr("测试"),
                false,
            );
            if s.e.zip_editable() {
                self.button(
                    Action::Advanced(Page::Edit),
                    rect(608., 69., 110., 40.),
                    '\u{e70f}',
                    crate::language::tr("编辑 ZIP"),
                    false,
                );
            }
            if !s.e.edits.is_empty() {
                self.button(
                    Action::Apply,
                    rect(730., 69., 124., 40.),
                    '\u{e74e}',
                    &crate::language::localized_format!("保存 ({})", "Save ({})", s.e.edits.pending_count()),
                    true,
                );
                self.tab(rect(860., 69., 72., 40.), Action::Discard, crate::language::tr("放弃"), false);
            } else if s.e.active_edit.is_some() {
                self.tab(
                    rect(730., 69., 116., 40.),
                    Action::WriteBack,
                    crate::language::tr("立即回写"),
                    true,
                );
                self.tab(
                    rect(850., 69., 116., 40.),
                    Action::EndEdit,
                    crate::language::tr("结束编辑"),
                    false,
                );
            }
        } else {
            self.button(
                Action::Advanced(Page::History),
                rect(235., 69., 140., 40.),
                '\u{e81c}',
                crate::language::tr("最近打开"),
                false,
            );
            self.p.fill(rect(23., 131., w - 46., h - 204.), 20., self.c.card);
            self.label(
                rect(72., 163., 505., 59.),
                crate::language::tr("选择一个压缩包"),
                28.,
                self.c.text,
            );
            self.label(
                rect(73., 224., 862., 34.),
                crate::language::tr("将归档拖到这里，或按 Ctrl+O 打开。按 Ctrl+N 可创建多格式压缩包。"),
                16.,
                self.c.dim,
            );
            if s.prefs.recent_archives.is_empty() {
                self.label(rect(73., 290., 600., 46.), crate::language::tr("暂无最近打开"), 15., self.c.dim);
            }
            for (i, p) in s.prefs.recent_archives.iter().take(((h - 408.) / 49.) as usize).enumerate() {
                let label = crate::app::recent_label(p, p);
                let r = rect(65., 290. + i as f32 * 49., w - 144., 46.);
                self.text(&label, r.inset(10., 0.), 15., 450, self.c.text);
                self.hit(r, Action::Recent(i), crate::language::localized_format!("最近打开 {label}", "Recently opened: {label}"));
            }
            return;
        }
        self.glyph(
            rect(981. + dx, 70., 40., 38.),
            Action::Grid,
            '\u{e8a9}',
            crate::language::tr("切换缩略图"),
        );
        self.glyph(
            rect(1031. + dx, 70., 40., 38.),
            Action::Sidebar,
            '\u{e700}',
            crate::language::tr("侧边栏"),
        );
        self.glyph(
            rect(1081. + dx, 70., 40., 38.),
            Action::Inspector,
            '\u{e890}',
            crate::language::tr("预览面板"),
        );
        for (i, (a, g, t)) in [
            (Action::Back, '\u{e72b}', crate::language::tr("后退")),
            (Action::Forward, '\u{e72a}', crate::language::tr("前进")),
            (Action::Up, '\u{e74a}', crate::language::tr("上一级")),
            (Action::Reload, '\u{e72c}', crate::language::tr("刷新")),
        ]
        .into_iter()
        .enumerate()
        {
            self.glyph(rect(21. + i as f32 * 39., 121., 36., 36.), a, g, t);
        }
        let path = if s.filter.dir_path.is_empty() {
            crate::language::tr("根目录")
        } else {
            &s.filter.dir_path
        };
        self.button(
            Action::Path,
            rect(185., 120., 657. + dx, 37.),
            '\u{e8b7}',
            path,
            false,
        );
        self.tab(
            rect(853. + dx, 120., 87., 37.),
            Action::AllDirs,
            if s.filter.search_all {
                crate::language::tr("全归档")
            } else {
                crate::language::tr("当前目录")
            },
            s.filter.search_all,
        );
        self.button(
            Action::Search,
            rect(945. + dx, 120., if s.filter.query.is_empty() && s.filter.category.is_none() { 183. } else { 140. }, 37.),
            '\u{e721}',
            if s.filter.query.is_empty() {
                crate::language::tr("搜索归档")
            } else {
                &s.filter.query
            },
            false,
        );
        if !s.filter.query.is_empty() || s.filter.category.is_some() {
            // Keep the real clear-filter action available only when a filter is active.
            self.glyph(
                rect(1090. + dx, 120., 38., 37.),
                Action::Clear,
                '\u{e894}',
                crate::language::tr("清除筛选"),
            );
        }
        let layout = browser_layout(s);
        if let Some(sidebar) = layout.sidebar {
            let (x, w) = (sidebar.x, sidebar.w);
            self.p.fill(sidebar, 16., self.c.card);
            self.text(
                crate::language::tr("归档目录"),
                rect(x + 17., 181., 125., 36.),
                14.,
                600,
                self.c.dim,
            );
            for (slot, node) in
                s.e.tree
                    .nodes()
                    .iter()
                    .skip(s.tree_offset)
                    .take(tree_capacity(s))
                    .enumerate()
            {
                let r = rect(x + 7., 220. + slot as f32 * 34., w - 14., 33.);
                let title = if node.full_path.is_empty() {
                    crate::language::tr("根目录")
                } else {
                    &node.name
                };
                if node.full_path == s.filter.dir_path {
                    self.p.fill(r, 8., self.c.accent.alpha(0.16));
                }
                let indent = (node.full_path.matches('/').count() as f32 * 9.).min(48.);
                self.p.icon(
                    '\u{e8b7}',
                    rect(r.x + indent, r.y, 32., 33.),
                    15.,
                    self.c.accent,
                );
                self.text(
                    title,
                    rect(r.x + 32. + indent, r.y, r.w - indent - 35., 33.),
                    14.,
                    450,
                    self.c.text,
                );
                self.hit(
                    r,
                    Action::Folder(node.id),
                    crate::language::localized_format!("目录 {}", "Folder {}", node.full_path),
                );
            }
            self.text(crate::language::tr("分类"), rect(x + 17., 465. + dy, 100., 32.), 13., 550, self.c.dim);
            for (i, (label, key)) in CATEGORIES.into_iter().enumerate() {
                let label = crate::language::tr(label);
                self.tab(
                    rect(
                        x + 6. + i as f32 % 2. * (w - 12.) / 2.,
                        500. + dy + (i / 2) as f32 * 34.,
                        (w - 14.) / 2.,
                        31.,
                    ),
                    Action::Category(i),
                    label,
                    s.filter.category.as_deref().unwrap_or("all") == key,
                );
            }
            if s.prefs.show_recent_sidebar {
                self.tab(
                    rect(x + 8., 642. + dy, w - 16., 33.),
                    Action::Advanced(Page::History),
                    crate::language::tr("最近打开"),
                    false,
                );
            }
        }
        if let Some(inspector) = layout.inspector {
            self.p.fill(inspector, 16., self.c.card);
            self.preview(s, inspector.inset(12., 12.), false);
        }
        let (x, width, right) = (layout.list.x, layout.list.w, layout.list.right());
        self.p.fill(layout.list, 16., self.c.well);
        if s.grid {
            self.tiles(s, x, width, layout.tile_columns())
        } else {
            self.table(s, x, width)
        }
        // Fade only the row edges, keeping headers and pagination clear.
        let top = if s.grid { 186. } else { 215. };
        let bottom = if s.grid {
            top + (s.capacity() / layout.tile_columns()) as f32 * 149.
        } else {
            top + s.capacity() as f32 * (s.prefs.density.row_height() + 6.)
        };
        let shade = self.c.tint.1;
        for (y, visible, alpha) in [
            (top, s.offset > 0, (0.8, 0.)),
            (
                bottom - 10.,
                s.offset + s.capacity() < s.rows.len(),
                (0., 0.8),
            ),
        ] {
            if visible {
                self.p.fill_gradient(
                    rect(x + 4., y, width - 8., 10.),
                    0.,
                    &[(0., shade.alpha(alpha.0)), (1., shade.alpha(alpha.1))],
                    false,
                );
            }
        }
        self.text(
            &crate::language::localized_format!("{} 项   ·   已选 {}", "{} entries   ·   {} selected", s.rows.len(), s.selected.len()),
            rect(x + 15., 645. + dy, width - 185., 34.),
            13.,
            450,
            self.c.dim,
        );
        if !s.grid {
            self.glyph(
                rect(right - 165., 644. + dy, 36., 34.),
                Action::ColumnScroll(false),
                '\u{e76b}',
                crate::language::tr("向左滚动列"),
            );
            self.glyph(
                rect(right - 126., 644. + dy, 36., 34.),
                Action::ColumnScroll(true),
                '\u{e76c}',
                crate::language::tr("向右滚动列"),
            );
        }
        for (j, (a, g, l)) in [
            (Action::Page(false), '\u{e70e}', crate::language::tr("上一页")),
            (Action::Page(true), '\u{e70d}', crate::language::tr("下一页")),
        ]
        .into_iter()
        .enumerate()
        {
            self.glyph(rect(right - 85. + j as f32 * 39., 644. + dy, 37., 34.), a, g, l);
        }
    }

    fn table(&mut self, s: &State, x: f32, width: f32) {
        let active = s.active_columns();
        let widths = s
            .prefs
            .column_widths
            .unwrap_or(crate::app::DEFAULT_COL_WIDTHS);
        let mut cols = vec![];
        let mut left = x + 41.;
        let extra = widths
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != 0 && active[*i])
            .map(|(_, v)| *v)
            .sum::<f32>();
        for (i, (sort, title)) in SORTS.iter().enumerate() {
            let title = &crate::language::tr(title);
            if !active[i] || i > 0 && i <= s.horizontal {
                continue;
            }
            let w = if i == 0 {
                if s.prefs.column_widths.is_some() {
                    widths[0].clamp(110., (width - 170.).max(110.))
                } else {
                    (width - extra - 56.).max(138.)
                }
            } else {
                widths[i].min((x + width - left - 6.).max(61.))
            };
            if left + w > x + width - 6. {
                break;
            }
            let label = if s.filter.sort_col == *sort {
                format!("{title} {}", if s.filter.sort_asc { "↑" } else { "↓" })
            } else {
                title.to_string()
            };
            let r = rect(left, 177., w, 36.);
            self.text(&label, r, 13., 550, self.c.dim);
            self.hit(r, Action::Sort(*sort), crate::language::localized_format!("排序 {title}", "Sort by {title}"));
            cols.push((i, left, w));
            left += w;
        }
        self.glyph(
            rect(x + 4., 178., 32., 34.),
            Action::SelectAll,
            '\u{e762}',
            crate::language::tr("全选"),
        );
        let h = s.prefs.density.row_height() + 6.;
        let cap = s.capacity();
        for (k, row) in s.rows.iter().enumerate().skip(s.offset).take(cap) {
            let y = 215. + (k - s.offset) as f32 * h;
            let r = rect(x + 5., y, width - 10., h - 1.);
            let active = row.entry_index.is_some_and(|i| s.selected.contains(&i));
            let changed = row
                .entry_index
                .is_some_and(|i| s.e.edits.deletes.contains(&i));
            if active {
                self.p.fill(r, 7., self.c.accent.alpha(0.15));
            }
            self.p
                .fill(rect(x + 12., y, width - 24., 1.), 0., self.c.line);
            self.p.icon(
                if row.is_virtual_dir {
                    '\u{e8b7}'
                } else if active {
                    '\u{e73a}'
                } else {
                    '\u{e739}'
                },
                rect(x + 5., y, 31., h),
                15.,
                if active || row.is_virtual_dir {
                    self.c.accent
                } else {
                    self.c.dim
                },
            );
            let name = row
                .entry_index
                .and_then(|i| s.e.edits.renames.get(&i))
                .unwrap_or(&row.display_name);
            for &(col, px, w) in &cols {
                let v = match col {
                    0 => name.clone(),
                    1 => size(row.size),
                    2 => row.packed.map(size).unwrap_or_else(|| "—".into()),
                    3 => row.file_type.clone(),
                    4 => row
                        .modified
                        .map(|d| format!("{:04}-{:02}-{:02}", d.0, d.1, d.2))
                        .unwrap_or_default(),
                    5 => row
                        .ratio
                        .map(|n| format!("{:.1}%", n * 100.))
                        .unwrap_or_else(|| "—".into()),
                    6 => row.crc.map(|v| format!("{v:08X}")).unwrap_or_default(),
                    7 => {
                        if row.encrypted {
                            crate::language::tr("是").into()
                        } else {
                            crate::language::tr("否").into()
                        }
                    }
                    8 => row.method.clone(),
                    _ => row.encoding.into(),
                };
                let r = rect(px, y, w - 6., h);
                self.text(
                    &v,
                    r,
                    s.prefs.density.font_size(),
                    450,
                    if changed {
                        self.c.bad
                    } else if col == 0 {
                        self.c.text
                    } else {
                        self.c.dim
                    },
                );
                if col != 0 && !v.is_empty() {
                    self.info(r, v);
                }
            }
            if !row.is_virtual_dir {
                self.hit(
                    rect(x + 4., y, 33., h),
                    Action::Select(k),
                    crate::language::localized_format!("选择 {name}", "Select {name}"),
                )
            }
            self.hit(
                rect(x + 38., y, width - 43., h),
                Action::Row(k),
                format!(
                    "{} {name}",
                    if row.is_virtual_dir {
                        crate::language::tr("打开目录")
                    } else {
                        crate::language::tr("选中")
                    }
                ),
            );
        }
        if s.rows.is_empty() {
            self.label(
                rect(x + 26., 252., width - 52., 38.),
                crate::language::tr("没有匹配的条目"),
                14.,
                self.c.dim,
            );
        }
    }
    fn tiles(&mut self, s: &State, x: f32, width: f32, columns: usize) {
        let w = (width - 20.) / columns as f32;
        for (i, row) in s.rows.iter().enumerate().skip(s.offset).take(s.capacity()) {
            let r = rect(
                x + 11. + ((i - s.offset) % columns) as f32 * w,
                186. + ((i - s.offset) / columns) as f32 * 149.,
                w - 5.,
                143.,
            );
            self.p.fill(
                r,
                10.,
                if row.entry_index.is_some_and(|i| s.selected.contains(&i)) {
                    self.c.accent.alpha(0.15)
                } else {
                    self.c.card
                },
            );
            let area = rect(r.x + 6., r.y + 7., r.w - 12., 100.);
            if let Some(Ok((img, _))) = row.entry_index.and_then(|i| s.e.thumbs.get(&i)) {
                self.p.image_fit(&bitmap(img), area, 1.);
            } else {
                self.p.icon(
                    if row.is_virtual_dir {
                        '\u{e8b7}'
                    } else {
                        '\u{e8a5}'
                    },
                    area,
                    32.,
                    self.c.accent,
                );
            }
            self.text(
                &row.display_name,
                rect(r.x + 8., r.y + 108., r.w - 16., 30.),
                13.,
                450,
                self.c.text,
            );
            let label = if row.is_virtual_dir {
                crate::language::tr("打开目录")
            } else {
                crate::language::tr("选中")
            };
            self.hit(r, Action::Row(i), format!("{label} {}", row.display_name));
        }
    }
    fn preview(&mut self, s: &State, area: Rect, large: bool) {
        let x = area.x;
        let mut body = area;
        if !large {
            self.tab(
                rect(x, area.y, 63., 33.),
                Action::Metadata(false),
                crate::language::tr("预览"),
                !s.meta,
            );
            self.tab(
                rect(x + 67., area.y, 80., 33.),
                Action::Metadata(true),
                crate::language::tr("元数据"),
                s.meta,
            );
            self.glyph(
                rect(area.right() - 75., area.y, 35., 33.),
                Action::Copy,
                '\u{e8c8}',
                crate::language::tr("复制"),
            );
            self.glyph(
                rect(area.right() - 37., area.y, 35., 33.),
                Action::Advanced(Page::Viewer),
                '\u{e740}',
                crate::language::tr("放大预览"),
            );
            body = rect(x, area.y + 46., area.w, area.h - 88.);
        }
        let b = rect(x, area.bottom() - 36., area.w, 35.);
        if s.meta {
            self.metadata_table(body, &s.metadata(), s.preview_offset);
            let file = s.metadata_file();
            let checksum =
                s.e.checksum
                    .as_ref()
                    .filter(|hash| Some(hash.index) == file);
            if let Some(hash) = checksum {
                self.info(
                    body,
                    crate::language::localized_format!(
                        "文件校验和 · CRC32 {:08X} · SHA-256 {}", "File checksums · CRC32 {:08X} · SHA-256 {}",
                        hash.crc32, hash.sha256
                    ),
                );
                self.tab(
                    rect(x, b.y, b.w / 2., b.h),
                    Action::CopyHash(false),
                    crate::language::tr("复制 CRC32"),
                    false,
                );
                self.tab(
                    rect(x + b.w / 2., b.y, b.w / 2., b.h),
                    Action::CopyHash(true),
                    crate::language::tr("复制 SHA-256"),
                    false,
                );
            } else if file.is_some() {
                self.tab(b, Action::Checksum, crate::language::tr("计算校验和"), false);
            }
        } else {
            let current = s
                .metadata_file()
                .is_some_and(|index| s.e.preview_path.first() == Some(&index));
            match s.e.preview.as_ref().filter(|_| current) {
                Some(Preview::Text(text)) => {
                    let content = if text.trim().is_empty() {
                        crate::language::tr("文档没有可显示的正文")
                    } else {
                        text
                    };
                    self.paragraph(body, content, s.preview_offset);
                }
                Some(Preview::Notice(message)) => {
                    self.paragraph(body, crate::language::tr(message), s.preview_offset);
                }
                Some(Preview::Binary { .. }) => {
                    self.paragraph(body, crate::language::tr("暂不支持此文件格式的预览"), 0);
                }
                Some(Preview::PdfPage {
                    pixels,
                    page,
                    count,
                }) => {
                    let image_area = if large {
                        rect(body.x, body.y, body.w, body.h - 44.)
                    } else {
                        body
                    };
                    self.p.image_fit(&bitmap(pixels), image_area, 1.);
                    let button_width = 68.;
                    if *page > 0 {
                        self.tab(
                            rect(b.x, b.y, button_width, b.h),
                            Action::PdfTurn(-1),
                            crate::language::tr("上一页"),
                            false,
                        );
                    }
                    if page + 1 < *count {
                        self.tab(
                            rect(b.right() - button_width, b.y, button_width, b.h),
                            Action::PdfTurn(1),
                            crate::language::tr("下一页"),
                            false,
                        );
                    }
                    self.label(
                        rect(
                            b.x + button_width + 6.,
                            b.y,
                            (b.w - 2. * button_width - 12.).max(10.),
                            b.h,
                        ),
                        &crate::language::localized_format!("第 {} / {} 页", "Page {} of {}", page + 1, count),
                        13.,
                        self.c.text,
                    );
                }
                Some(Preview::Picture { pixels, original }) => {
                    let zoom = if large { s.zoom } else { 1. };
                    self.p.clip(body);
                    self.p.image_fit(
                        &bitmap(pixels),
                        rect(
                            body.cx() - body.w * zoom / 2. + if large { s.pan[0] } else { 0. },
                            body.cy() - body.h * zoom / 2. + if large { s.pan[1] } else { 0. },
                            body.w * zoom,
                            body.h * zoom,
                        ),
                        1.,
                    );
                    self.p.unclip();
                    self.label(
                        b,
                        &format!(
                            "{} × {}   ·   {:.0}%",
                            original[0],
                            original[1],
                            zoom * 100.
                        ),
                        13.,
                        self.c.dim,
                    );
                }
                Some(Preview::Directory(dir)) => {
                    for (i, e) in dir
                        .entries
                        .iter()
                        .enumerate()
                        .skip(s.preview_offset)
                        .take((body.h / 34.) as usize)
                    {
                        let r = rect(x, body.y + (i - s.preview_offset) as f32 * 34., area.w, 33.);
                        self.text(&e.name, r, 14., 450, self.c.text);
                        if s.nested_available(i) {
                            self.hit(r, Action::Nested(i), crate::language::localized_format!("嵌套预览 {}", "Preview nested entry {}", e.name));
                        } else {
                            self.info(r, &e.name);
                        }
                    }
                }
                None if s.busy && s.selected.len() == 1 => self.paragraph(body, &s.message, 0),
                None => self.metadata_table(body, &s.metadata(), 0),
            }
        }
        if s.e.preview_path.len() > 1 {
            self.tab(rect(x, b.y, 127., 34.), Action::NestedUp, crate::language::tr("上层归档"), true);
        }
    }
    fn metadata_table(&mut self, area: Rect, text: &str, offset: usize) {
        let label_width = metadata_label_width(area.w, self.font_scale);
        for (i, (label, value)) in metadata_rows(text, area.w, self.font_scale)
            .into_iter()
            .skip(offset)
            .take((area.h / 24.) as usize)
            .enumerate()
        {
            let y = area.y + 24. * i as f32;
            if let Some(label) = label {
                self.label(rect(area.x, y, label_width - 8., 24.), label, 13., self.c.dim);
                self.label(
                    rect(area.x + label_width, y, area.w - label_width, 24.),
                    value,
                    13.,
                    self.c.text,
                );
            } else {
                self.label(rect(area.x, y, area.w, 24.), value, 13., self.c.text);
            }
        }
    }
    fn paragraph(&mut self, area: Rect, text: &str, offset: usize) {
        let max = (area.h / 22.) as usize;
        let width = (area.w / 7.8).max(6.) as usize;
        for (i, line) in wrapped_lines(text, width)
            .skip(offset)
            .take(max)
            .enumerate()
        {
            self.label(
                rect(area.x, area.y + 22. * i as f32, area.w, 22.),
                line.trim_end_matches('\r'),
                13.,
                self.c.text,
            );
        }
    }
    fn tasks(&mut self, s: &State) {
        let (w, h) = dimensions(s);
        let dx = w - DESK.0;
        self.glyph(rect(27., 78., 40., 38.), Action::Back, '\u{e72b}', crate::language::tr("返回"));
        self.label(
            rect(77., 71., 510., 46.),
            if s.quick {
                crate::language::tr("资源管理器任务")
            } else {
                crate::language::tr("任务详情")
            },
            24.,
            self.c.text,
        );
        if s.quick {
            self.tab(
                rect(445. + dx, 77., 317., 38.),
                Action::Advanced(Page::Tasks),
                if s.close_at.is_some() {
                    crate::language::tr("4 秒后关闭 · 点击保留窗口")
                } else {
                    crate::language::tr("完成后保留窗口")
                },
                false,
            );
        }
        self.button(
            Action::Copy,
            rect(774. + dx, 77., 174., 38.),
            '\u{e8c8}',
            crate::language::tr("复制诊断信息"),
            false,
        );
        self.button(
            Action::Reveal,
            rect(956. + dx, 77., 163., 38.),
            '\u{e8b7}',
            crate::language::tr("打开输出目录"),
            false,
        );
        self.p.fill(rect(28., 143., w - 56., h - 227.), 18., self.c.card);
        let p = s.e.progress.as_ref();
        let f = p
            .map_or(
                if s.e.task_state == crate::worker::TaskState::Succeeded {
                    1.
                } else {
                    0.
                },
                |v| v.fraction,
            )
            .clamp(0., 1.);
        self.p
            .ring(119., 238., 53., 7., f, self.c.accent, self.c.track);
        self.text(
            &if p.is_some_and(|v| v.indeterminate) {
                "…".into()
            } else {
                format!("{:.0}%", f * 100.)
            },
            rect(87., 217., 85., 40.),
            22.,
            600,
            self.c.text,
        );
        self.label(rect(210., 189., 862. + dx, 40.), &s.e.status, 18., self.c.text);
        if let Some(v) = p {
            self.label(
                rect(210., 235., 874. + dx, 34.),
                &crate::language::localized_format!(
                    "{} / {}    ·    {}/s    ·    {} / {} 项    ·    {:.1} 秒{}", "{} / {}    ·    {}/s    ·    {} / {} items    ·    {:.1} s{}",
                    size(v.bytes_done),
                    size(v.bytes_total),
                    size(v.speed_bps as u64),
                    v.item_done,
                    v.item_total,
                    v.elapsed_secs,
                    v.eta_secs
                        .map(|t| crate::language::localized_format!("    ·    预计剩余 {t:.0} 秒", "    ·    About {t:.0} s left"))
                        .unwrap_or_default()
                ),
                14.,
                self.c.dim,
            );
            self.label(rect(210., 269., 874. + dx, 34.), &v.current, 13., self.c.dim);
        }
        if let Some(sample) = s.metrics.samples.back() {
            let max = s
                .metrics
                .samples
                .iter()
                .map(|s| s.throughput_bps)
                .fold(1., f64::max);
            let values = s
                .metrics
                .samples
                .iter()
                .map(|s| (s.throughput_bps / max) as f32)
                .collect::<Vec<_>>();
            self.p.chart(
                rect(62., 326., 1016. + dx, 93.),
                &values,
                2.,
                self.c.accent,
                true,
            );
            self.label(
                rect(62., 423., 1011. + dx, 36.),
                &crate::language::localized_format!(
                    "CPU  {:.1}%     读取 {}/s     写入 {}/s     线程 {} / {}", "CPU  {:.1}%     Read {}/s     Write {}/s     Threads {} / {}",
                    sample.process_cpu_pct.unwrap_or_default(),
                    size(sample.io_read_bps.unwrap_or_default() as u64),
                    size(sample.io_write_bps.unwrap_or_default() as u64),
                    sample.active_threads,
                    sample.configured_threads
                ),
                14.,
                self.c.dim,
            );
        }
        self.paragraph(rect(62., 465., w - 142., h - 573.), &s.task_report(), s.panel);
    }
}
fn metadata_label_width(width: f32, font_scale: f32) -> f32 {
    (if crate::language::english() { 118. } else { 94. } * font_scale).min(width * 0.50)
}

pub(crate) fn metadata_rows(text: &str, width: f32, font_scale: f32) -> Vec<(Option<&str>, &str)> {
    let unit = 7.8 * font_scale.max(0.75);
    let full = (width / unit).max(6.) as usize;
    let value_width = ((width - metadata_label_width(width, font_scale)) / unit).max(6.) as usize;
    let mut rows = Vec::new();
    for (i, line) in text.lines().enumerate() {
        // The first line is the filename, which may itself contain spaces.
        if i != 0 && let Some((label, value)) = line.split_once("    ") {
            for (j, part) in wrapped_lines(value, value_width).enumerate() {
                rows.push((Some(if j == 0 { label } else { "" }), part));
            }
        } else {
            rows.extend(wrapped_lines(line, full).map(|part| (None, part)));
        }
    }
    rows
}

#[test]
fn larger_workspace_increases_visible_rows_and_usable_pane_space() {
    let mut state = State::default();
    state.page = Page::Browse;
    state.prefs.show_sidebar = true;
    state.prefs.show_inspector = true;
    state.prefs.sidebar_width = 340.;
    state.prefs.inspector_width = 420.;
    let normal = browser_layout(&state);
    let rows = state.capacity();
    let folders = tree_capacity(&state);
    let fields = field_capacity(&state);

    state.set_viewport((1728., 1128.));
    let large = browser_layout(&state);
    assert!(large.list.w > normal.list.w && large.list.h > normal.list.h);
    assert!(state.capacity() > rows);
    assert!(tree_capacity(&state) > folders);
    assert!(field_capacity(&state) > fields);
    assert_eq!(large.sidebar.unwrap().w, 340.);
    assert_eq!(large.inspector.unwrap().w, 420.);
    assert_eq!(large.inspector.unwrap().right(), 1728. - 22.);
}

#[cfg(test)]
#[test]
fn metadata_table_keeps_filename_and_aligns_property_values() {
    let rows = metadata_rows("name    with spaces\n类型    文件\n原始大小    2 KB", 244., 1.);
    assert_eq!(rows, vec![(None, "name    with spaces"), (Some(crate::language::tr("类型")), crate::language::tr("文件")), (Some(crate::language::tr("原始大小")), "2 KB")]);
}

pub fn wrapped_lines(text: &str, width: usize) -> impl Iterator<Item = &str> {
    text.split('\n').flat_map(move |line| {
        let mut rest = Some(line);
        std::iter::from_fn(move || {
            let line = rest.take()?;
            let mut used = 0;
            for (i, c) in line.char_indices() {
                used += if c.is_ascii() { 1 } else { 2 };
                if used > width && i > 0 {
                    rest = Some(&line[i..]);
                    return Some(&line[..i]);
                }
            }
            Some(line)
        })
    })
}

pub(crate) fn bitmap(image: &image::RgbaImage) -> std::rc::Rc<Bitmap> {
    let mut data = image.as_raw().clone();
    for px in data.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
        if px[3] != 255 {
            let a = px[3] as u16;
            for channel in &mut px[..3] {
                *channel = ((*channel as u16 * a + 127) / 255) as u8;
            }
        }
    }
    Bitmap::new(image.width(), image.height(), data)
}
