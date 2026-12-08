// canvas::edit —— 从 canvas.rs 拆出的 edit 部分。
use super::*;

pub(crate) static mut SELECTED: Option<usize> = None;
pub(crate) static mut DRAG_LAST: Option<Point> = None;
// ---------- 选择 / 移动 / 缩放 ----------
/// 拖动模式掩码：0 = 没在拖；1/2/4/8 = 左/右/上/下（组合成角点）；0x80 = 整体移动
pub(crate) const EDIT_MOVE: u8 = 0x80;
pub(crate) static mut EDIT_MASK: u8 = 0;
pub(crate) static mut EDIT_IDX: usize = usize::MAX;
/// 按下时的鼠标位置
pub(crate) static mut EDIT_P0: Option<Point> = None;
/// 按下时图元的外接框（缩放的基准）
pub(crate) static mut EDIT_BB0: Option<Rect> = None;
/// 按下时图元的一份副本 —— 每次移动都从它重算，
/// 避免「连续缩放时误差累积」把图形越缩越歪
pub(crate) static mut EDIT_BASE: Option<Shape> = None;
/// 本次拖动是否已经补记过一步撤销历史。
/// 单击选中 / 单击不拖动不该产生历史，所以在 `edit_drag` 第一次真正改了
/// 几何时才补记（用 EDIT_BASE 还原出「按下之前」的样子）。
pub(crate) static mut EDIT_HISTORY_DONE: bool = false;

/// 最上面一个可选中的图元下标（右键退出工具后自动选中它）
pub(crate) fn last_selectable(state_ptr: *const RefCell<AppState>) -> Option<usize> {
    if state_ptr.is_null() {
        return None;
    }
    let st = unsafe { (*state_ptr).borrow() };
    st.shapes.iter().rposition(|s| s.selectable())
}

/// 绘制工具下的「刚生成图元」优先编辑。
///
/// 与 `edit_begin` 的区别：只认**当前选中的那一个**，不做全量命中重选。
/// 否则只要屏幕上有一个图形，用户就再也没法在它附近画新图形了 —— 每次
/// 按下都会被当成「选中并移动旧图元」。这里的手柄/内部命中仅服务于
/// 「生成即选中」这个临时编辑态；按在空白处会清掉选中并正常开始新图形。
///
/// 返回 true 表示这次按下进入了一次移动/缩放拖动，调用方不要再 begin_draw。
pub(crate) fn edit_selected_only(st: &mut AppState, p: Point) -> bool {
    let Some(idx) = (unsafe { SELECTED }) else {
        return false;
    };
    if idx >= st.shapes.len() || !st.shapes[idx].selectable() {
        return false;
    }
    let bb = st.shapes[idx].bbox();
    // 手柄优先（可能压在别的图元上），其后才是「落在图元内 = 整体移动」
    let mut mask = match &st.shapes[idx] {
        Shape::Spotlight { center, radius }
        | Shape::Magnifier { center, radius, .. } => {
            crate::render::circle_handle_hit(center.x, center.y, *radius, p, 10.0)
        }
        _ => crate::render::handle_hit(bb, p, 8.0),
    };
    if mask == 0 && bb.contains(p, 0.0) {
        mask = EDIT_MOVE;
    }
    if mask == 0 {
        return false;
    }
    begin_edit_drag(st, idx, mask, p, bb);
    true
}

/// 按下：判断这次是「缩放某个图元」「移动某个图元」还是「重新选中」。
/// 返回 true 表示点到了图形（开始一次拖动），false 表示点在空白处。
pub(crate) fn edit_begin(st: &mut AppState, p: Point) -> bool {
    // 1) 已经有选中的：先看是不是按在手柄上（手柄优先，因为手柄可能压到别的图元上）
    if let Some(idx) = unsafe { SELECTED } {
        if idx < st.shapes.len() {
            let bb = st.shapes[idx].bbox();
            // 圆形图元用圆周上的 4 个控制点，其它图形用外接框的 8 个手柄。
            // 手柄优先，且容差给得宽一点（10px 的方块 + 8px 余量）：
            // 实测 4px 时用户只要点偏 10px 就会变成「整体移动」，很难抓到角点。
            let mut mask = match &st.shapes[idx] {
                Shape::Spotlight { center, radius }
                | Shape::Magnifier { center, radius, .. } => {
                    crate::render::circle_handle_hit(center.x, center.y, *radius, p, 10.0)
                }
                _ => crate::render::handle_hit(bb, p, 8.0),
            };
            if mask == 0 && bb.contains(p, 0.0) {
                mask = EDIT_MOVE;
            }
            if mask != 0 {
                begin_edit_drag(st, idx, mask, p, bb);
                return true;
            }
        }
    }
    // 2) 没按在手柄/已选图元上 → 重新做一次命中测试
    unsafe { SELECTED = hit_shape(&st.shapes, p) };
    unsafe {
        EDIT_MASK = 0;
        EDIT_BASE = None;
        EDIT_IDX = usize::MAX;
    }
    match unsafe { SELECTED } {
        Some(idx) => {
            let bb = st.shapes[idx].bbox();
            begin_edit_drag(st, idx, EDIT_MOVE, p, bb);
            true
        }
        None => false,
    }
}

pub(crate) fn begin_edit_drag(st: &mut AppState, idx: usize, mask: u8, p: Point, bb: Rect) {
    unsafe {
        EDIT_IDX = idx;
        EDIT_MASK = mask;
        EDIT_P0 = Some(p);
        EDIT_BB0 = Some(bb);
        EDIT_BASE = Some(st.shapes[idx].clone());
        DRAG_LAST = Some(p);
        // 这一轮拖动还没改过任何东西，等第一次真的移动了再补记历史
        EDIT_HISTORY_DONE = false;
    }
}

/// 拖动中：返回 true 表示图形变了（需要重绘）
pub(crate) fn edit_drag(st: &mut AppState, p: Point) -> bool {
    let mask = unsafe { EDIT_MASK };
    let idx = unsafe { EDIT_IDX };
    if mask == 0 || idx == usize::MAX || idx >= st.shapes.len() {
        return false;
    }
    // let-else 的初始化表达式不能以 `}` 结尾（语法歧义），所以整段用括号包起来
    let (Some(base), Some(bb0), Some(p0)) = (unsafe {
        (
            (*std::ptr::addr_of!(EDIT_BASE)).clone(),
            *std::ptr::addr_of!(EDIT_BB0),
            *std::ptr::addr_of!(EDIT_P0),
        )
    }) else {
        return false;
    };
    // 留一份原始副本：下面 sh 会被改，补记历史时需要「按下之前」的样子
    let base_origin = base.clone();
    let mut sh = base;
    if mask == EDIT_MOVE {
        sh.translate(p.x - p0.x, p.y - p0.y);
    } else if let Shape::Spotlight { center, radius } = &mut sh {
        // 拖圆周上的控制点：圆心不动，半径跟着鼠标到圆心的距离走
        let d = ((p.x - center.x).powi(2) + (p.y - center.y).powi(2)).sqrt();
        *radius = d.clamp(SPOT_MIN, SPOT_MAX);
    } else if let Shape::Magnifier { center, radius, .. } = &mut sh {
        let d = ((p.x - center.x).powi(2) + (p.y - center.y).powi(2)).sqrt();
        *radius = d.clamp(MAG_MIN_R, MAG_MAX_R);
    } else {
        // 缩放：拖动哪条边就改哪条边，对角（或对边）保持不动当锚点
        let min = 8.0;
        let mut l = bb0.x;
        let mut r = bb0.right();
        let mut t = bb0.y;
        let mut b = bb0.bottom();
        if mask & 1 != 0 {
            l = p.x.min(r - min);
        }
        if mask & 2 != 0 {
            r = p.x.max(l + min);
        }
        if mask & 4 != 0 {
            t = p.y.min(b - min);
        }
        if mask & 8 != 0 {
            b = p.y.max(t + min);
        }
        let sx = ((r - l) / bb0.w.max(1.0)).max(0.01);
        let sy = ((b - t) / bb0.h.max(1.0)).max(0.01);
        let ax = if mask & 1 != 0 { bb0.right() } else { bb0.x };
        let ay = if mask & 4 != 0 { bb0.bottom() } else { bb0.y };
        sh.scale_about(Point::new(ax, ay), sx, sy);
    }
    // 第一次真正改了几何才补记一步历史：用按下时那份副本把被拖的图元换回去，
    // 还原出「按下之前」的整表。单纯点一下选中不产生历史，撤销不会空按一次。
    if !unsafe { EDIT_HISTORY_DONE } {
        let base_shape = base_origin.clone();
        crate::history::push_patched(st, |shapes| {
            if idx < shapes.len() {
                shapes[idx] = base_shape;
            }
        });
        unsafe {
            EDIT_HISTORY_DONE = true;
        }
    }
    st.shapes[idx] = sh;
    true
}

/// 松手：清掉拖动状态。若刚缩放的是马赛克，返回它的下标让调用方重新抓屏。
pub(crate) fn edit_end(st: &mut AppState) -> Option<usize> {
    let mask = unsafe { EDIT_MASK };
    let idx = unsafe { EDIT_IDX };
    unsafe {
        EDIT_MASK = 0;
        EDIT_IDX = usize::MAX;
        EDIT_P0 = None;
        EDIT_BB0 = None;
        EDIT_BASE = None;
    }
    if mask != 0 && mask != EDIT_MOVE && idx != usize::MAX {
        if matches!(st.shapes.get(idx), Some(Shape::Mosaic { .. })) {
            return Some(idx);
        }
    }
    None
}
