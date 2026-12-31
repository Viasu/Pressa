use super::*;
use smooth_compose::{
    Layer,
    glass::{fade, track},
};
use smooth_motion::{Animated, Motion, Style};
use std::{rc::Rc, time::Instant};
use windows::{
    UI::Composition::{ContainerVisual, SpriteVisual},
    core::h,
};

// One live surface and one reusable outgoing surface. Only the live paint
// supplies hit testing / UIA. Neither animation completion nor input waits.
pub(super) struct Sheet {
    pub root: ContainerVisual,
    pub layer: Layer,
    y: Animated,
    press: Option<Press>,
}
struct Press {
    center: SpriteVisual,
    bounds: Rect,
    scale: [Animated; 2],
}

impl Sheet {
    pub fn new(gfx: &Rc<Gfx>) -> WinResult<Self> {
        let root = gfx.compositor.CreateContainerVisual()?;
        let layer = gfx.layer()?;
        root.Children()?.InsertAtTop(&layer.visual)?;
        Ok(Self {
            root,
            layer,
            y: Animated::new(0.),
            press: None,
        })
    }
    pub fn transition(
        &mut self,
        incoming: bool,
        backwards: bool,
        s: f32,
        m: Motion,
        now: Instant,
    ) -> WinResult<()> {
        if m.reduced {
            return self.reset(incoming);
        }
        let dir = if backwards { -1. } else { 1. };
        let target = if incoming { 0. } else { -10. * dir * s };
        let fresh = incoming && self.y.settled(now);
        if fresh {
            self.y.set(10. * dir * s);
        }
        let spring = if backwards { m.retreat() } else { m.panel() };
        track(&self.root, h!("Offset.Y"), &mut self.y, target, spring, now)?;
        fade(
            &self.root,
            fresh.then_some(0.),
            if incoming { 1. } else { 0. },
            if incoming {
                m.content_in()
            } else {
                m.content_out()
            },
            Duration::ZERO,
        )
    }
    pub fn reset(&mut self, visible: bool) -> WinResult<()> {
        self.reset_press()?;
        track(
            &self.root,
            h!("Offset.Y"),
            &mut self.y,
            0.,
            None,
            Instant::now(),
        )?;
        fade(
            &self.root,
            None,
            if visible { 1. } else { 0. },
            Duration::ZERO,
            Duration::ZERO,
        )
    }
    // Slice the existing drawing surface without copying pixels. The center
    // includes text and icons, and the four stationary strips leave a hole.
    pub fn down(&mut self, r: Rect, m: Motion) -> WinResult<()> {
        if self.press.as_ref().is_none_or(|p| p.bounds != r) {
            self.reset_press()?;
            let size = self.layer.visual.Size()?;
            let (w, h) = (size.X, size.Y);
            let (x, y, bottom, right) = (
                r.x.round(),
                r.y.round(),
                r.bottom().round(),
                r.right().round(),
            );
            let c = self.root.Compositor()?;
            let center = c.CreateSpriteVisual()?;
            for (v, l, t, b, a) in [
                (c.CreateSpriteVisual()?, 0., 0., y, w),
                (c.CreateSpriteVisual()?, 0., bottom, h, w),
                (c.CreateSpriteVisual()?, 0., y, bottom, x),
                (c.CreateSpriteVisual()?, right, y, bottom, w),
                (center.clone(), x, y, bottom, right),
            ] {
                v.SetSize(size)?;
                v.SetBrush(self.layer.brush())?;
                v.SetClip(&c.CreateInsetClipWithInsets(l, t, w - a, h - b)?)?;
                self.root.Children()?.InsertAtTop(&v)?;
            }
            self.layer.visual.SetIsVisible(false)?;
            let mut pivot = center.CenterPoint()?;
            pivot.X = (x + right) / 2.;
            pivot.Y = (y + bottom) / 2.;
            center.SetCenterPoint(pivot)?;
            self.press = Some(Press {
                center,
                bounds: r,
                scale: [Animated::new(1.); 2],
            });
        }
        self.press_scale(true, m)
    }
    pub fn press_scale(&mut self, down: bool, m: Motion) -> WinResult<()> {
        if let Some(p) = &mut self.press {
            let now = Instant::now();
            let target = if down { 0.955 } else { 1. };
            if p.scale[0].target() != target {
                for (a, name) in p.scale.iter_mut().zip([h!("Scale.X"), h!("Scale.Y")]) {
                    track(
                        &p.center,
                        name,
                        a,
                        target,
                        if down { m.sink() } else { m.bounce() },
                        now,
                    )?;
                }
            }
        }
        Ok(())
    }
    pub fn reset_press(&mut self) -> WinResult<()> {
        if self.press.take().is_some() {
            self.root.Children()?.RemoveAll()?;
            self.layer.visual.SetIsVisible(true)?;
            self.root.Children()?.InsertAtTop(&self.layer.visual)?;
        }
        Ok(())
    }
    pub fn releasing(&self) -> bool {
        self.press
            .as_ref()
            .is_some_and(|p| p.scale[0].target() == 1.)
    }
    pub fn tick(&mut self, now: Instant) -> WinResult<()> {
        if self.releasing() && self.press.as_ref().unwrap().scale[0].settled(now) {
            self.reset_press()?;
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Fold {
    start: Option<(Instant, f32)>,
}
impl Fold {
    pub fn active(&self) -> bool {
        self.start.is_some()
    }
    pub fn click(&mut self, m: Motion) {
        let now = Instant::now();
        let from = self.sample(now, m);
        self.start = (!m.reduced).then_some((now, from));
    }
    pub fn sample(&mut self, now: Instant, m: Motion) -> f32 {
        let Some((start, from)) = self.start else {
            return 0.;
        };
        let t = now.duration_since(start).as_secs_f32() / m.logo().as_secs_f32();
        if m.reduced || t >= 1. {
            self.start = None;
            return 0.;
        }
        let ease = |u: f32| u * u * (3. - 2. * u);
        if t < 0.35 {
            from + (1. - from) * ease(t / 0.35)
        } else if m.style == Style::Calm {
            1. - ease((t - 0.35) / 0.65)
        } else if t < 0.78 {
            1. - 1.14 * ease((t - 0.35) / 0.43)
        } else {
            -0.14 * (1. - ease((t - 0.78) / 0.22))
        }
    }
}
pub(super) fn paint_logo(
    layer: &Layer,
    state: &State,
    s: f32,
    fold: &mut Fold,
    m: Motion,
) -> WinResult<()> {
    let r = view::logo_bounds(state.page);
    let mut pos = layer.visual.Offset()?;
    pos.X = r.x * s;
    pos.Y = r.y * s;
    layer.visual.SetOffset(pos)?;
    let t = fold.sample(Instant::now(), m);
    layer.paint(r.w, r.h, s, |p| {
        crate::logo::draw(p, rect(0., 0., r.w, r.h), view::colors(state), t)
    })
}

// Integrate in rows (one grid row = four items). Commit only visible
// integer changes, so input and accessibility always use the painted rows.
pub(super) struct Wheel {
    curve: Animated,
    last: usize,
    stride: usize,
    count: usize,
}
impl Wheel {
    pub fn push(slot: &mut Option<Self>, state: &mut State, step: i32, m: Motion) {
        let stride = state.row_stride();
        let max = state
            .rows
            .len()
            .saturating_sub(state.capacity())
            .div_ceil(stride);
        let row = state.offset / stride;
        let old = slot
            .take()
            .filter(|w| w.valid(state) && (w.curve.target() - row as f32) * step as f32 > 0.);
        let base = old.as_ref().map_or(row, |w| w.curve.target() as usize);
        let end = base.saturating_add_signed(3 * step as isize).min(max);
        state.scroll(step);
        if end * stride != state.offset {
            let mut curve = old.map_or_else(
                || Animated::new((state.offset / stride) as f32),
                |w| w.curve,
            );
            curve.go(Instant::now(), end as f32, m.feedback());
            *slot = Some(Self {
                curve,
                last: state.offset,
                stride,
                count: state.rows.len(),
            });
        }
    }
    pub fn valid(&self, s: &State) -> bool {
        s.page == Page::Browse
            && self.count == s.rows.len()
            && self.last == s.offset
            && self.stride == s.row_stride()
    }
    pub fn tick(slot: &mut Option<Self>, s: &mut State, now: Instant) -> bool {
        let Some(mut w) = slot.take().filter(|w| w.valid(s)) else {
            return false;
        };
        let row = w.curve.value(now).round() as usize;
        let current = s.offset / w.stride;
        let end = w.curve.target() as usize;
        let next = row.clamp(current.min(end), current.max(end));
        s.offset = next * w.stride;
        w.last = s.offset;
        if next != end {
            *slot = Some(w);
        }
        next != current
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn motion_fold_restarts_in_place_and_respects_calm() {
        let now = Instant::now();
        for style in [Style::Springy, Style::Calm] {
            let mut fold = Fold {
                start: Some((now, 0.)),
            };
            let m = Motion {
                style,
                ..Default::default()
            };
            assert!((fold.sample(now + m.logo().mul_f32(0.35), m) - 1.).abs() < 0.001);
            let rebound = fold.sample(now + m.logo().mul_f32(0.78), m);
            assert_eq!(rebound < 0., style == Style::Springy);
            assert_eq!(fold.sample(now + m.logo(), m), 0.);
            assert!(!fold.active());
            fold.click(Motion { reduced: true, ..m });
            assert!(!fold.active());
        }
    }

    #[test]
    #[ignore = "Windows compositor"]
    fn motion_interrupted_controls_and_layers() -> anyhow::Result<()> {
        native_paint(|gfx| {
            let mut sheet = Sheet::new(gfx)?;
            let frame = Frame::new(gfx, (500., 500.), 0., smooth_shapes::color::Color::WHITE)?;
            for scale in [1., 1.5, 2.] {
                sheet.layer.paint(240., 240., scale, |_| {})?;
                for m in [
                    Motion::default(),
                    Motion {
                        style: Style::Calm,
                        ..Default::default()
                    },
                    Motion {
                        reduced: true,
                        ..Default::default()
                    },
                ] {
                    let t = Instant::now();
                    sheet.transition(false, false, scale, m, t)?;
                    let t = t + Duration::from_millis(43);
                    let before = sheet.y.at(t);
                    sheet.transition(true, true, scale, m, t)?;
                    assert_eq!(before, sheet.y.at(t));
                    for y in [10., 90., 10., 90.] {
                        let r = scaled(rect(10., y, 160., 34.), scale);
                        frame.go(r, 10. * scale, m.follow(), m.content_in())?;
                        if !m.reduced {
                            sheet.down(r, m)?;
                            assert_eq!(sheet.press.as_ref().unwrap().scale[0].target(), 0.955);
                            sheet.press_scale(false, m)?;
                            assert!(sheet.releasing());
                        }
                        frame.hide(m.content_out())?;
                    }
                    sheet.tick(t + Duration::from_secs(3))?;
                    assert!(sheet.press.is_none());
                    sheet.reset(true)?;
                }
            }
            Ok(())
        })
    }
}
