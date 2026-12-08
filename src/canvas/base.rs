// canvas::base —— 从 canvas.rs 拆出的 base 部分。
use super::*;

// ---------- 双层画布：静态底图 + 浮层 ----------
// 底图 = 背景 + 所有已提交图元 + 擦除孔，只在「图元/擦除/换屏」变化时重建；
// 浮层 = 选中框、马赛克抓手、正在画的那一笔预览，每帧只重画这一小块。
pub(crate) static mut BASE_PTR: usize = 0;
pub(crate) static mut BASE_TRANSPARENT: bool = false;
pub(crate) static mut BASE_SHAPES_LEN: usize = usize::MAX;
pub(crate) static mut BASE_ERASE_LEN: usize = usize::MAX;
pub(crate) static mut OVERLAY_BB: Option<(i32, i32, i32, i32)> = None;

/// 矩形并集（坐标已裁到画布内）
pub(crate) fn union_bb(
    a: Option<(i32, i32, i32, i32)>,
    b: Option<(i32, i32, i32, i32)>,
) -> Option<(i32, i32, i32, i32)> {
    match (a, b) {
        (None, x) => x,
        (x, None) => x,
        (Some(p), Some(q)) => Some((
            p.0.min(q.0),
            p.1.min(q.1),
            p.2.max(q.2),
            p.3.max(q.3),
        )),
    }
}

/// 把图形外接矩形换算成「裁到画布内的整数像素矩形」，四周留 pad
pub(crate) fn bb_rect(bb: Rect, pad: f32, cw: i32, ch: i32) -> (i32, i32, i32, i32) {
    let x0 = (bb.x - pad).floor().max(0.0) as i32;
    let y0 = (bb.y - pad).floor().max(0.0) as i32;
    let x1 = (bb.right() + pad).ceil().min(cw as f32) as i32;
    let y1 = (bb.bottom() + pad).ceil().min(ch as f32) as i32;
    (x0, y0, x1.max(x0), y1.max(y0))
}

/// 这一帧要画的浮层覆盖了哪块区域（选中框 / 马赛克抓手 / 实时预览）。
/// 只重画这一块，比整屏重来省一个数量级。
pub(crate) unsafe fn overlay_region(
    st: &crate::shape::AppState,
    cw: i32,
    ch: i32,
) -> Option<(i32, i32, i32, i32)> {
    let mut reg: Option<(i32, i32, i32, i32)> = None;
    if let Some(idx) = SELECTED {
        if idx < st.shapes.len() {
            // 马赛克工具下激活框本来就有虚线抓手，不再叠通用选中框
            let already_dashed = st.tool == Tool::Mosaic && ACTIVE_MOSAIC == idx;
            if !already_dashed {
                let bb = match &st.shapes[idx] {
                    // 圆形图元只画圆周上的 4 个圆点
                    Shape::Magnifier { center, radius, .. } => Rect {
                        x: center.x - radius,
                        y: center.y - radius,
                        w: radius * 2.0,
                        h: radius * 2.0,
                    },
                    other => other.bbox(),
                };
                reg = union_bb(reg, Some(bb_rect(bb, 14.0, cw, ch)));
            }
        }
    }
    if st.tool == Tool::Mosaic
        && ACTIVE_MOSAIC != usize::MAX
        && ACTIVE_MOSAIC < st.shapes.len()
    {
        if let Shape::Mosaic { rect, .. } = &st.shapes[ACTIVE_MOSAIC] {
            reg = union_bb(reg, Some(bb_rect(*rect, 14.0, cw, ch)));
        }
    }
    // 实时预览：正在画的那一笔
    if let Some(sh) = &CURRENT_DRAWING {
        reg = union_bb(reg, Some(bb_rect(sh.bbox(), 24.0, cw, ch)));
    }
    // 实时预览：多边形橡皮筋 + 顶点小圆点
    if !CURRENT_POLY.is_empty() {
        let mut bb: Option<Rect> = None;
        for p in CURRENT_POLY.iter().chain(POLY_RUBBER.iter()) {
            let r = Rect {
                x: p.x,
                y: p.y,
                w: 0.0,
                h: 0.0,
            };
            bb = Some(match bb {
                None => r,
                Some(q) => Rect {
                    x: q.x.min(r.x),
                    y: q.y.min(r.y),
                    w: q.right().max(r.right()) - q.x.min(r.x),
                    h: q.bottom().max(r.bottom()) - q.y.min(r.y),
                },
            });
        }
        if let Some(bb) = bb {
            reg = union_bb(reg, Some(bb_rect(bb, 18.0, cw, ch)));
        }
    }
    reg
}

/// 重建静态底图：背景 + 全部已提交图元 + 按时间顺序打的擦除孔。
pub(crate) unsafe fn build_base(
    f: &Frame,
    transparent: bool,
    state_ptr: *const RefCell<AppState>,
    shapes_len: usize,
    erasures_len: usize,
) {
    if BASE_PTR == 0 {
        match Frame::new(f.w, f.h) {
            Some(b) => BASE_PTR = Box::into_raw(Box::new(b)) as usize,
            None => {
                crate::dbg::log("底图分配失败，本帧退化为直接清屏");
                return;
            }
        }
    }
    // 换屏后尺寸变了：旧底图作废，重建一块
    {
        let old = &*(BASE_PTR as *const Frame);
        if old.w != f.w || old.h != f.h {
            drop(Box::from_raw(BASE_PTR as *mut Frame));
            BASE_PTR = 0;
            return build_base(f, transparent, state_ptr, shapes_len, erasures_len);
        }
    }
    let b = &*(BASE_PTR as *const Frame);
    let bg_now = if transparent { BG_RGB } else { BG_PIXEL };
    if transparent {
        b.clear_transparent();
    } else {
        b.clear();
    }
    if !state_ptr.is_null() {
        if let Ok(st) = (*state_ptr).try_borrow() {
            // 擦除重放要「按时间顺序」夹在图元之间：某一笔画完之后才擦的孔，
            // 只能作用在它之前就存在的图元上，之后新画的图形要能盖在上面。
            // 不然擦过的位置会变成永久透明，后画的线在那里直接消失。
            let mut ei = punch_due_erasures(b, bg_now, 0, 0);
            for (i, sh) in st.shapes.iter().enumerate() {
                render_one(b, sh);
                ei = punch_due_erasures(b, bg_now, ei, i + 1);
            }
            // 图元被删掉 / 撤销变少时，`after` 已经超过总数的记录没有作用对象了，
            // 保持不打孔——否则会变成满屏透明洞。
            let _ = ei;
            // 穿透态：per-pixel 分层窗口在 alpha=0 的像素上会让鼠标直接穿透，
            // WM_NCHITTEST 连调用都不会有。空心图形（矩形 / 椭圆）内部就是 alpha=0，
            // 点在内部右键 / 点选全都失效（用户反馈的「右键不能关闭图元」）。
            // 把可选图元的外接矩形抬到 alpha=1（肉眼不可见），鼠标才会落回画布。
            if CLICK_THROUGH {
                for sh in &st.shapes {
                    if sh.selectable() {
                        let bb = sh.bbox();
                        b.lift_alpha((bb.x, bb.y, bb.w, bb.h), 1);
                    }
                }
            }
        }
    }
    b.fix_alpha();
    BASE_TRANSPARENT = transparent;
    BASE_SHAPES_LEN = shapes_len;
    BASE_ERASE_LEN = erasures_len;
    // 底图刚把所有擦除记录重放完，正在拖的那一笔也就整笔都打进底图了
    ERASE_PUNCHED = if ERASE_CUR != usize::MAX {
        ERASURES.last().map(|s| s.pts.len()).unwrap_or(0)
    } else {
        0
    };
}

/// 浮层：选中框、马赛克抓手、正在画的那一笔预览。
/// 全部画在「显示帧」上（底图已经拷进来了），因此每帧可以整块丢。
pub(crate) unsafe fn draw_overlay(f: &Frame, state_ptr: *const RefCell<AppState>) {
    if !state_ptr.is_null() {
        if let Ok(st) = (*state_ptr).try_borrow() {
            // 选中框
            if let Some(idx) = SELECTED {
                if idx < st.shapes.len() {
                    let already_dashed = st.tool == Tool::Mosaic && ACTIVE_MOSAIC == idx;
                    if !already_dashed {
                        match &st.shapes[idx] {
                            // 圆形图元只画圆周上的 4 个圆点，不套外接方框
                            Shape::Magnifier { center, radius, .. } => {
                                Renderer::new(f.dc())
                                    .selection_circle(center.x, center.y, *radius);
                            }
                            other => Renderer::new(f.dc()).selection_box(other.bbox()),
                        }
                    }
                }
            }
            // 马赛克虚线框：只在「马赛克工具 + 激活状态」下显示，
            // 它就是拖边框缩放的抓手
            if st.tool == Tool::Mosaic
                && ACTIVE_MOSAIC != usize::MAX
                && ACTIVE_MOSAIC < st.shapes.len()
            {
                if let Shape::Mosaic { rect, .. } = &st.shapes[ACTIVE_MOSAIC] {
                    Renderer::new(f.dc()).selection_box(*rect);
                }
            }
        }
    }

    // 正在绘制的图形（实时预览）
    if let Some(sh) = &CURRENT_DRAWING {
        match sh {
            // 马赛克要松手才抓屏打码，拖动过程中只给一个虚线框
            Shape::Mosaic { rect, .. } => {
                Renderer::new(f.dc()).dashed_rect(*rect, 0.0, Color::rgb(0x33, 0x38, 0x40), 4.0);
                Renderer::new(f.dc()).dashed_rect(*rect, 0.0, COLOR_WHITE, 2.0);
            }
            other => render_one(f, other),
        }
    }
    if !CURRENT_POLY.is_empty() {
        // 预览把「光标当前位置」也接上去，形成橡皮筋。
        // 已经落定的那几段画实线，最后一截（下一点还没落定）画虚线，
        // 一眼就能看出哪儿是定死的、哪儿还跟着光标飘。
        let (c, w) = if state_ptr.is_null() {
            (Color::rgb(255, 77, 79), 4.0)
        } else {
            match (*state_ptr).try_borrow() {
                Ok(st) => (st.color, st.width),
                Err(_) => (Color::rgb(255, 77, 79), 4.0),
            }
        };
        // 顶点缓冲复用同一块内存（每帧重排一遍），不再 clone 一条新 Vec
        if CURRENT_POLY.len() >= 2 {
            let mut buf = std::mem::take(&mut POLY_PREVIEW);
            buf.clear();
            buf.extend_from_slice(&CURRENT_POLY);
            let solid = Shape::Polyline {
                points: buf,
                color: c,
                width: w,
            };
            render_one(f, &solid);
            // 渲染完把缓冲还回去，下一帧继续用同一块容量
            if let Shape::Polyline { points, .. } = solid {
                POLY_PREVIEW = points;
            }
        }
        let rubber = POLY_RUBBER.or(if CURRENT_POLY.len() == 1 {
            Some(CURRENT_POLY[0])
        } else {
            None
        });
        if let (Some(r), Some(last)) = (rubber, CURRENT_POLY.last()) {
            Renderer::new(f.dc()).dashed_line(*last, r, c, w);
        }
        // 顶点小标记，方便看"下一点从哪出发"
        if let Some(last) = CURRENT_POLY.last() {
            let b = CreateSolidBrush(COLORREF(
                ((c.blue() as u32) << 16) | ((c.green() as u32) << 8) | c.red() as u32,
            ));
            let d = 8.0;
            let old = SelectObject(f.dc(), HGDIOBJ(b.0));
            let op = SelectObject(f.dc(), GetStockObject(NULL_PEN));
            Ellipse(
                f.dc(),
                (last.x - d / 2.0) as i32,
                (last.y - d / 2.0) as i32,
                (last.x + d / 2.0) as i32,
                (last.y + d / 2.0) as i32,
            );
            SelectObject(f.dc(), op);
            SelectObject(f.dc(), old);
            let _ = DeleteObject(HGDIOBJ(b.0));
        }
    }
}
