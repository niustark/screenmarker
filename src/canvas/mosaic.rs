// canvas::mosaic —— 从 canvas.rs 拆出的 mosaic 部分。
use super::*;

// ---------- 马赛克框（可拖边框调整大小） ----------
/// 当前「激活」的马赛克图元下标（usize::MAX = 无）。只有它显示虚线框。
pub(crate) static mut ACTIVE_MOSAIC: usize = usize::MAX;
/// 缩放/移动状态：位 1=左 2=右 4=上 8=下 16=整体移动
pub(crate) static mut MZ_MASK: u8 = 0;
pub(crate) static mut MZ_IDX: usize = usize::MAX;
pub(crate) static mut MZ_P0: Option<Point> = None;
pub(crate) static mut MZ_RECT0: Option<Rect> = None;
/// 马赛克框最小尺寸
pub(crate) const MZ_MIN: f32 = 24.0;
/// 马赛克框默认尺寸（宽度按需求翻倍，高度不变）
pub(crate) const MZ_DEFAULT: (f32, f32) = (320.0, 90.0);

/// 选中的马赛克用滚轮改大小（马赛克工具下改的是当前激活的那个框）。
///
/// 缩放后必须重抓一次像素：马赛克是「截图 + 打码」的静态位图，
/// 只改矩形不重抓的话，图会被拉伸得一片糊。
pub fn resize_mosaic(up: bool) -> bool {
    let sp = st_ptr();
    if sp.is_null() {
        return false;
    }
    if !mark_wheel_if(|s| matches!(s, Shape::Mosaic { .. })) {
        return false;
    }
    let idx = {
        let st = unsafe { (*sp).borrow() };
        let sel = (unsafe { SELECTED }).filter(|i| matches!(st.shapes.get(*i), Some(Shape::Mosaic { .. })));
        let am = unsafe { ACTIVE_MOSAIC };
        let active = if am != usize::MAX && matches!(st.shapes.get(am), Some(Shape::Mosaic { .. }))
        {
            Some(am)
        } else {
            None
        };
        match sel {
            Some(i) => Some(i),
            None if st.tool == Tool::Mosaic => active,
            None => None,
        }
    };
    let Some(idx) = idx else {
        return false;
    };

    let k = if up { 1.12 } else { 1.0 / 1.12 };
    let (sw, sh) = {
        let (_, _, w, h) = screen_bounds();
        (w as f32, h as f32)
    };
    {
        let mut st = unsafe { (*sp).borrow_mut() };
        if let Some(Shape::Mosaic { rect, .. }) = st.shapes.get_mut(idx) {
            let cx = rect.center().x;
            let cy = rect.center().y;
            let w = (rect.w * k).clamp(MZ_MIN, sw);
            let h = (rect.h * k).clamp(MZ_MIN, sh);
            rect.w = w;
            rect.h = h;
            rect.x = (cx - w / 2.0).clamp(0.0, (sw - w).max(0.0));
            rect.y = (cy - h / 2.0).clamp(0.0, (sh - h).max(0.0));
            crate::dbg::logf!(
                "滚轮 马赛克尺寸 {:.0}x{:.0}",
                rect.w, rect.h
            );
        }
    }
    // 重新抓屏打码（内部会 hide/show 画布并重绘）
    mosaic_refresh(idx);
    true
}

/// 判断点落在矩形哪几条边上（0 = 不在边框上）
pub(crate) fn mosaic_handle(r: Rect, p: Point, tol: f32) -> u8 {
    let mut m = 0u8;
    let in_v = p.y >= r.y - tol && p.y <= r.bottom() + tol;
    let in_h = p.x >= r.x - tol && p.x <= r.right() + tol;
    if in_v && (p.x - r.x).abs() <= tol {
        m |= 1;
    }
    if in_v && (p.x - r.right()).abs() <= tol {
        m |= 2;
    }
    if in_h && (p.y - r.y).abs() <= tol {
        m |= 4;
    }
    if in_h && (p.y - r.bottom()).abs() <= tol {
        m |= 8;
    }
    m
}

/// 新建马赛克框：点一下就给一个 320×90 的虚线框，并立刻抓取该区域打码
pub(crate) fn mosaic_create(st: &mut AppState, p: Point) -> usize {
    unsafe {
        let (sw, sh) = {
            let (_, _, mw, mh) = screen_bounds();
            (mw as f32, mh as f32)
        };
        let w = MZ_DEFAULT.0.min(sw);
        let h = MZ_DEFAULT.1.min(sh);
        let x = p.x.min((sw - w).max(0.0)).max(0.0);
        let y = p.y.min((sh - h).max(0.0)).max(0.0);
        st.shapes.push(Shape::Mosaic {
            rect: Rect { x, y, w, h },
            pixmap: None,
            pixmap_w: 0,
            pixmap_h: 0,
        });
        let idx = st.shapes.len() - 1;
        ACTIVE_MOSAIC = idx;
        // 马赛克也是「点一下直接落定」：除了自己的抓手索引，同时进通用选中态，
        // 这样切到别的工具后仍能选中、拖动、拉手柄缩放它。
        SELECTED = Some(idx);
        idx
    }
}

/// 按当前矩形重新抓屏打码。
///
/// 关键点：抓屏前必须把画布藏起来 —— 马赛克只存在于我们这个分层窗口里，
/// 窗口一藏，露出来的就是「没被马赛克污染」的真实画面，可以反复重抓。
pub(crate) fn mosaic_refresh(idx: usize) {
    let sp = st_ptr();
    if sp.is_null() {
        return;
    }
    let (rect, block) = {
        let st = unsafe { (*sp).borrow() };
        if idx >= st.shapes.len() {
            return;
        }
        match st.shapes[idx] {
            Shape::Mosaic { rect, .. } => (rect, (st.width * 2.0).max(8.0) as i32),
            _ => return,
        }
    };
    let (rx, ry) = (rect.x as i32, rect.y as i32);
    let (rw, rh) = (rect.w as i32, rect.h as i32);
    if rw < 2 || rh < 2 {
        return;
    }
    let h = hwnd_of();
    hide_canvas(h);
    let cap = capture_client(rx, ry, rw, rh);
    // show_canvas 内部会 repaint（会 borrow state），所以必须等上面的借用结束
    show_canvas(h);
    if let Some((data, cw, ch)) = cap {
        let px = pixelate(&data, cw, ch, block);
        {
            let mut st = unsafe { (*sp).borrow_mut() };
            if let Some(Shape::Mosaic {
                pixmap,
                pixmap_w,
                pixmap_h,
                ..
            }) = st.shapes.get_mut(idx)
            {
                *pixmap = Some(Rc::new(px));
                *pixmap_w = cw;
                *pixmap_h = ch;
            }
        }
        // show_canvas() 里那次重绘发生在 pixmap 写回之前，画出来的仍是
        // 「只有虚线框、没有马赛克」的旧状态。补一次重绘，新建/缩放后
        // 当场就能看到打码效果，不必等鼠标再动一下才刷新。
        repaint_global();
    }
}
