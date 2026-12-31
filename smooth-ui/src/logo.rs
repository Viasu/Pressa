use smooth_compose::Painter;
use smooth_shapes::{
    Rect,
    color::{Color, Palette, rgb},
};

/// Theme-aware rendering of the approved hand-drawn folding-paper mark.
/// The glass remains fixed; only the paper neck and lobes contract during the fold.
pub fn draw(p: &Painter, r: Rect, c: Palette, fold: f32) {
    use smooth_compose::Bitmap;
    use std::{cell::RefCell, rc::Rc};
    thread_local! {
        static FOLD_MARK: RefCell<Option<([u8; 4], Vec<Rc<Bitmap>>)>> =
            const { RefCell::new(None) };
    }
    let unit = r.w.min(r.h) / 32.;
    let (base, ink) = if c.dark || c.tint.0 == Color::BLACK {
        (rgb(0x282725), rgb(0xfff4df))
    } else {
        (rgb(0xf5f1ed), rgb(0x292623))
    };
    let glass = base.mix(c.accent, 0.055);
    p.fill_gradient(
        r, 10. * unit,
        &[
            (0., glass.mix(Color::WHITE, if c.dark { 0.10 } else { 0.30 }).alpha(0.94)),
            (1., glass.alpha(0.87)),
        ],
        false,
    );
    p.stroke(r.inset(0.5 * unit, 0.5 * unit), 9.5 * unit, unit, ink.alpha(0.16));

    let quant = |v: f32| (v.clamp(0., 1.) * 255.).round() as u8;
    let key = [quant(ink.b), quant(ink.g), quant(ink.r), quant(ink.a)];
    FOLD_MARK.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.as_ref().is_none_or(|(old, _)| *old != key) {
            let Ok(image) = image::load_from_memory_with_format(
                include_bytes!("wordmarks/folded-line.png"), image::ImageFormat::Png,
            ) else { return; };
            let atlas = image.into_luma8();
            let size = atlas.width();
            if size == 0 || atlas.height() != size * 11 { return; }
            let mut frames = Vec::with_capacity(11);
            for index in 0..11 {
                let mask = image::imageops::crop_imm(&atlas, 0, index * size, size, size).to_image();
                let mut bgra = Vec::with_capacity((size * size * 4) as usize);
                for coverage in mask.into_raw() {
                    let a = ((u16::from(coverage) * u16::from(key[3]) + 127) / 255) as u8;
                    let channel = |v: u8| ((u16::from(v) * u16::from(a) + 127) / 255) as u8;
                    bgra.extend_from_slice(&[channel(key[0]), channel(key[1]), channel(key[2]), a]);
                }
                frames.push(Bitmap::new(size, size, bgra));
            }
            *cache = Some((key, frames));
        }
        if let Some((_, frames)) = &*cache {
            let index = (fold.clamp(-0.25, 1.) * 8. + 2.).round() as usize;
            p.image_fit(&frames[index], r.inset(3. * unit, 3. * unit), 1.);
        }
    });
}

/// Draw the approved Pressa wordmark using a cached, theme-tinted coverage asset.
pub fn draw_wordmark(p: &Painter, area: Rect, ink: Color, handwritten: bool, font_scale: f32) -> bool {
    use smooth_compose::Bitmap;
    use std::{cell::RefCell, rc::Rc};
    thread_local! {
        static WORDMARKS: RefCell<[Option<([u8; 4], Rc<Bitmap>)>; 2]> =
            const { RefCell::new([None, None]) };
    }
    let quant = |v: f32| (v.clamp(0., 1.) * 255.).round() as u8;
    let key = [quant(ink.b), quant(ink.g), quant(ink.r), quant(ink.a)];
    WORDMARKS.with(|cache| {
        let mut cache = cache.borrow_mut();
        let index = if handwritten { 1 } else { 0 };
        if cache[index].as_ref().is_none_or(|(k, _)| *k != key) {
            let bytes: &[u8] = if handwritten {
                include_bytes!("wordmarks/handwritten.png")
            } else {
                include_bytes!("wordmarks/geometric.png")
            };
            let Ok(decoded) = image::load_from_memory_with_format(bytes, image::ImageFormat::Png) else {
                return false;
            };
            let mask = decoded.into_luma8();
            let (w, h) = mask.dimensions();
            if w == 0 || h == 0 { return false; }
            let mut bgra = Vec::with_capacity((w * h * 4) as usize);
            for coverage in mask.into_raw() {
                let a = ((u16::from(coverage) * u16::from(key[3]) + 127) / 255) as u8;
                let channel = |v: u8| ((u16::from(v) * u16::from(a) + 127) / 255) as u8;
                bgra.extend_from_slice(&[channel(key[0]), channel(key[1]), channel(key[2]), a]);
            }
            cache[index] = Some((key, Bitmap::new(w, h, bgra)));
        }
        let Some((_, bitmap)) = &cache[index] else { return false; };
        let target_h = (if handwritten { 36. } else { 20. }) * font_scale;
        let k = (area.w / bitmap.w as f32)
            .min(area.h / bitmap.h as f32)
            .min(target_h / bitmap.h as f32);
        let w = bitmap.w as f32 * k;
        let h = bitmap.h as f32 * k;
        let dest = smooth_shapes::rect(area.x, area.y + (area.h - h) * 0.5, w, h);
        p.image_fit(bitmap, dest, 1.);
        true
    })
}
