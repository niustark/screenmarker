// canvas::wheel —— 从 canvas.rs 拆出的 wheel 部分。
use super::*;

/// 聚光灯是否处于「按下拖动」中
pub(crate) static mut SPOT_DRAG: bool = false;
/// 聚光灯是否处于「拖边框改大小」中
pub(crate) static mut SPOT_RESIZE: bool = false;
/// 聚光灯拖动的上一个鼠标位置（按位移挪框，避免框跳到光标下）
pub(crate) static mut SPOT_P0: Option<Point> = None;

/// 聚光灯：点一下就给的默认外框（像素）
pub(crate) const SPOT_DEF_W: f32 = 320.0;
pub(crate) const SPOT_DEF_H: f32 = 200.0;
/// 聚光灯外框的圆角半径
pub(crate) const SPOT_CORNER: f32 = 28.0;
/// 聚光灯宽高的上下限
pub(crate) const SPOT_MIN: f32 = 60.0;
pub(crate) const SPOT_MAX: f32 = 4000.0;
/// 每格滚轮缩放的比例（乘性缩放比加减固定值手感更均匀）
pub(crate) const SPOT_ZOOM: f32 = 1.10;

/// 滚轮缩放聚光灯框（由全局滚轮钩子在 Spotlight 工具下调用）。
/// 优先缩放选中的那个，没选中就缩放最后画的那个。中心保持不动，宽高等比缩放。
pub fn zoom_spotlight(up: bool) {
    let sp = st_ptr();
    if sp.is_null() {
        return;
    }
    if !mark_wheel_if(|s| matches!(s, Shape::Spotlight { .. })) {
        return;
    }
    let mut changed = false;
    {
        // 借用必须在 repaint 之前结束，否则 repaint 里的 borrow 会撞车
        let mut st = unsafe { (*sp).borrow_mut() };
        let sel = unsafe { SELECTED }.filter(|i| {
            matches!(st.shapes.get(*i), Some(Shape::Spotlight { .. }))
        });
        let idx = sel.or_else(|| {
            st.shapes
                .iter()
                .rposition(|s| matches!(s, Shape::Spotlight { .. }))
        });
        if let Some(i) = idx {
            if let Some(Shape::Spotlight { rect, .. }) = st.shapes.get_mut(i) {
                let k = if up { SPOT_ZOOM } else { 1.0 / SPOT_ZOOM };
                let cx = rect.x + rect.w / 2.0;
                let cy = rect.y + rect.h / 2.0;
                let nw = (rect.w * k).clamp(SPOT_MIN, SPOT_MAX);
                let nh = (rect.h * k).clamp(SPOT_MIN, SPOT_MAX);
                rect.x = cx - nw / 2.0;
                rect.y = cy - nh / 2.0;
                rect.w = nw;
                rect.h = nh;
                crate::dbg::logf!("滚轮 聚光框 {:.0}x{:.0}", nw, nh);
                changed = true;
            }
        }
    }
    if changed {
        repaint_global();
    }
}

/// 当前选中图元的类型：0 普通/无，1 放大镜，2 聚光灯，3 序号，4 马赛克。
/// 滚轮要根据它决定「调范围 / 调倍率 / 调大小」。
pub fn selected_kind() -> u8 {
    unsafe {
        let Some(i) = SELECTED else {
            return 0;
        };
        let sp = st_ptr();
        if sp.is_null() {
            return 0;
        }
        match (*sp).borrow().shapes.get(i) {
            Some(Shape::Magnifier { .. }) => 1,
            Some(Shape::Spotlight { .. }) => 2,
            Some(Shape::Number { .. }) => 3,
            Some(Shape::Mosaic { .. }) => 4,
            _ => 0,
        }
    }
}

/// 选中的普通图形用滚轮等比缩放（矩形/圆/箭头/折线/波浪/自由手绘/文字）。
/// 以图形中心为锚点，乘性缩放，改完立即重绘。
/// 滚轮改图元前的历史记账：先确认车上确实有这类图元再记，
/// 免得「滚了一格但什么也没改」也占掉一步撤销。
pub(crate) fn mark_wheel_if<F: Fn(&Shape) -> bool>(pred: F) -> bool {
    let sp = st_ptr();
    if sp.is_null() {
        return false;
    }
    let has = match unsafe { (*sp).try_borrow() } {
        Ok(st) => st.shapes.iter().any(|s| pred(s)),
        Err(_) => false,
    };
    if has {
        mark_coalesced(crate::history::K_WHEEL);
    }
    has
}

pub fn zoom_selected(up: bool) -> bool {
    let sp = st_ptr();
    if sp.is_null() {
        return false;
    }
    let Some(i) = (unsafe { SELECTED }) else {
        return false;
    };
    // 目标图元存在且不是「有专门滚轮语义的圆形图元」时才算一次缩放
    let ok = match unsafe { (*sp).try_borrow() } {
        Ok(st) => match st.shapes.get(i) {
            Some(s) => !matches!(
                s,
                Shape::Spotlight { .. }
                    | Shape::Magnifier { .. }
                    | Shape::Number { .. }
                    | Shape::Mosaic { .. }
            ),
            None => false,
        },
        Err(_) => false,
    };
    if !ok {
        return false;
    }
    mark_coalesced(crate::history::K_WHEEL);
    let mut done = false;
    {
        let mut st = unsafe { (*sp).borrow_mut() };
        if i < st.shapes.len() {
            // 圆形图元（放大镜/聚光灯/序号）有各自专门的滚轮语义，
            // 这里只处理「普通几何图形」；水印不可选中，自然到不了这。
            let is_circle = matches!(
                st.shapes[i],
                Shape::Spotlight { .. }
                    | Shape::Magnifier { .. }
                    | Shape::Number { .. }
                    | Shape::Mosaic { .. }
            );
            if !is_circle {
                let bb = st.shapes[i].bbox();
                let c = bb.center();
                let k = if up { 1.10 } else { 1.0 / 1.10 };
                st.shapes[i].scale_about(c, k, k);
                crate::dbg::logf!("滚轮 选中图元缩放 k={k:.3}");
                done = true;
            }
        }
    }
    if done {
        repaint_global();
    }
    done
}

/// 滚轮总入口（由全局滚轮钩子调用）。返回 true 表示已经被图元消费掉，
/// 不再去调线宽；返回 false 则由调用方走「调线宽/字号」。
///
/// 分工：
///   水印工具   —— 直接滚轮完全放行给下层程序（浏览器/网页照常上下滚动），
///                 Ctrl+滚轮才缩放已生成的水印
///   有选中图元 —— 滚轮一律缩放「选中的这一个」，**与当前工具无关**。
///                 「生成即选中」后工具往往还是矩形/画笔，以前只有 Select
///                 才缩放，于是画完直接滚滚轮仍只是在调线宽。
///   没选中     —— 按工具原有语义；普通绘制工具回落到调线宽/字号
pub fn handle_wheel(up: bool, ctrl: bool) -> bool {
    let sp = st_ptr();
    if sp.is_null() {
        return false;
    }
    let tool = unsafe { (*sp).borrow().tool };

    // 水印：直接滚轮什么都不做。返回 true 是为了拦住 dispatch 里的
    // adjust_width()，否则每滚一格都会改线宽、整屏重绘，穿透态还会蜂鸣。
    // 滚轮消息本身从不吞（mouse_proc 一律 CallNextHookEx），下层程序照收。
    if tool == Tool::Watermark {
        if ctrl {
            zoom_watermark(up);
        }
        return true;
    }

    // 选中态优先：矩形/椭圆/箭头/波浪/手绘/折线/文字等比缩放；
    // 圆形与马赛克走各自的专有缩放（本质同样是在改这个图元的大小）。
    if has_selection() {
        return match selected_kind() {
            1 => {
                if ctrl {
                    zoom_magnifier(up);
                } else {
                    resize_magnifier(up);
                }
                true
            }
            2 => {
                zoom_spotlight(up);
                true
            }
            3 => resize_number(up),
            4 => resize_mosaic(up),
            _ => zoom_selected(up),
        };
    }

    // 没有选中：保留各工具原有的滚轮语义
    match tool {
        Tool::Magnifier => {
            if ctrl {
                zoom_magnifier(up);
            } else {
                resize_magnifier(up);
            }
            true
        }
        Tool::Spotlight => {
            zoom_spotlight(up);
            true
        }
        Tool::Mosaic => resize_mosaic(up),
        _ => false,
    }
}

/// Ctrl + 滚轮缩放已生成的水印（仅水印工具下生效）。
///
/// 改的是「线宽滑块」这个唯一基准再同步到水印 shape：之后改颜色 / 拖滑块
/// 时 sync_watermark() 会把同一个字号派生出来，不会把缩放结果刷回去。
pub fn zoom_watermark(up: bool) -> bool {
    let sp = st_ptr();
    if sp.is_null() {
        return false;
    }
    let k = if up { 1.10 } else { 1.0 / 1.10 };
    let (size, n) = {
        let mut st = unsafe { (*sp).borrow_mut() };
        st.width = (st.width * k).clamp(1.0, 40.0);
        let size = watermark_size(st.width);
        let mut n = 0;
        for sh in st.shapes.iter_mut() {
            if let Shape::Watermark { size: sz, .. } = sh {
                *sz = size;
                n += 1;
            }
        }
        (size, n)
    };
    crate::dbg::logf!("水印 Ctrl+滚轮缩放 个数={n} size={size:.1}");
    repaint_global();
    crate::toolbar::refresh();
    true
}

/// 让已画的文字跟随「当前粗细滑块」的字号。
///
/// 只跟水印一样在「文字工具」下生效：别的工具改滑块不该把之前写好的字全变大小。
pub fn sync_text() {    let sp = st_ptr();
    if sp.is_null() {
        return;
    }
    let (fs, n) = {
        let mut st = unsafe { (*sp).borrow_mut() };
        if st.tool != Tool::Text {
            return;
        }
        let fs = text_size(st.width);
        let mut n = 0;
        for sh in st.shapes.iter_mut() {
            if let Shape::Text {
                rect,
                text,
                font_size,
                ..
            } = sh
            {
                *font_size = fs;
                // 字号变了外框也要跟着重算，否则字会溢出虚线框
                let (w, h) = measure_text_box(text, fs as i32, textedit::MIN_CHARS);
                rect.w = w;
                rect.h = h;
                n += 1;
            }
        }
        (fs, n)
    };
    crate::dbg::logf!("文字同步 个数={n} size={fs:.1}");
    crate::textedit::retune();
}

/// 让已画的序号跟随「当前颜色 + 粗细滑块」。
///
/// 序号工具下改颜色/滚轮调粗细，屏幕上的序号要立刻一起变 —— 这样它就是
/// 所见即所得的「当前样式」；离开序号工具后只同步被选中的那一个的颜色，
/// 不会把之前画好的一批序号一起改掉。
pub fn sync_number() {
    let sp = st_ptr();
    if sp.is_null() {
        return;
    }
    let (tool, color, radius) = {
        let st = unsafe { (*sp).borrow() };
        (st.tool, st.color, number_radius(st.width))
    };
    let sel = unsafe { SELECTED };
    let mut st = unsafe { (*sp).borrow_mut() };
    if tool == Tool::Number {
        // 只同步「刚画的那一个」：颜色/滚轮是给手上这个序号用的。
        // 全部一起改的话，之前画的一批序号会被一次性刷成同一个颜色，
        // 想给不同位置标不同颜色的序号就做不到了。
        let last = st
            .shapes
            .iter()
            .rposition(|s| matches!(s, Shape::Number { .. }));
        if let Some(i) = last {
            if let Some(Shape::Number {
                color: c,
                radius: r,
                ..
            }) = st.shapes.get_mut(i)
            {
                *c = color;
                *r = radius;
            }
        }
    } else if let Some(i) = sel {
        if let Some(Shape::Number { color: c, .. }) = st.shapes.get_mut(i) {
            *c = color;
        }
    }
    crate::dbg::logf!(
        "序号同步 color=({},{},{}) r={radius:.0}",
        color.red(),
        color.green(),
        color.blue()
    );
}

/// 选中的序号用滚轮调大小（选择态下生效）
pub fn resize_number(up: bool) -> bool {
    let sp = st_ptr();
    if sp.is_null() {
        return false;
    }
    if !mark_wheel_if(|s| matches!(s, Shape::Number { .. })) {
        return false;
    }
    let Some(i) = (unsafe { SELECTED }) else {
        return false;
    };
    let mut st = unsafe { (*sp).borrow_mut() };
    let mut done = false;
    if let Some(Shape::Number { radius, .. }) = st.shapes.get_mut(i) {
        let k = if up { 1.12 } else { 1.0 / 1.12 };
        *radius = (*radius * k).clamp(10.0, 400.0);
        crate::dbg::logf!("滚轮 序号半径 r={:.0}", radius);
        done = true;
    }
    drop(st);
    if done {
        repaint_global();
    }
    done
}

/// 收掉还没落定的折线（切工具时调用，免得半截折线挂在画面上）
pub fn finalize_pending() {
    let sp = st_ptr();
    if sp.is_null() {
        return;
    }
    let mut st = unsafe { (*sp).borrow_mut() };
    unsafe {
        POLY_RUBBER = None;
    }
    finalize_poly(&mut st);
}
