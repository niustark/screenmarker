// canvas::erase —— 从 canvas.rs 拆出的 erase 部分。
use super::*;

/// 一笔擦除：沿拖动路径把像素擦回透明。图元本身保留，
/// 所以擦掉的内容还能靠撤销回来（撤销栈里带着擦除记录）。
#[derive(Clone)]
pub struct EraseStroke {
    pub pts: Vec<(f32, f32)>,
    pub r: f32,
    /// 这一笔开始擦的时候已经画了多少个图元。重绘时按这个数分段打孔：
    /// 只擦「擦的时候已经存在的图元」，擦完之后新画的图形不受影响。
    pub after: usize,
}

pub(crate) static mut ERASURES: Vec<EraseStroke> = Vec::new();
/// 正在拖的这一笔的下标（usize::MAX = 没在擦）
pub(crate) static mut ERASE_CUR: usize = usize::MAX;
/// 当前这一笔里「已经打进底图」的点数。擦除是只增不改的操作，
/// 所以新点可以直接打进底图，不必每帧把所有擦除记录重放一遍。
pub(crate) static mut ERASE_PUNCHED: usize = 0;
/// 折线橡皮筋预览用的顶点缓冲：每帧复用同一块内存，不再 clone 一遍
pub(crate) static mut POLY_PREVIEW: Vec<Point> = Vec::new();

pub fn erase_save() -> Vec<EraseStroke> {
    unsafe { ERASURES.clone() }
}

pub fn erase_restore(v: Vec<EraseStroke>) {
    unsafe {
        ERASURES = v;
        ERASE_CUR = usize::MAX;
        ERASE_PUNCHED = 0;
    }
}

/// 换屏 / 清空画布：擦除记录跟着一起回收
pub fn erase_clear() {
    unsafe {
        ERASURES.clear();
        ERASE_CUR = usize::MAX;
        ERASE_PUNCHED = 0;
    }
}

pub fn erasing() -> bool {
    unsafe { ERASE_CUR != usize::MAX }
}

pub(crate) fn erase_stroke(r: f32, p: Point, after: usize) {
    unsafe {
        if ERASE_CUR == usize::MAX {
            ERASURES.push(EraseStroke {
                pts: vec![(p.x, p.y)],
                r,
                after,
            });
            ERASE_CUR = ERASURES.len() - 1;
            // 新的一笔：底图里还没有它的任何孔
            ERASE_PUNCHED = 0;
        } else if let Some(s) = ERASURES.last_mut() {
            // 同一个点不重复记，省内存也省重绘
            let dup = s
                .pts
                .last()
                .map(|q| (q.0 - p.x).abs() + (q.1 - p.y).abs() < 1.5)
                .unwrap_or(false);
            if !dup {
                s.pts.push((p.x, p.y));
            }
        }
    }
}

pub(crate) fn erase_stroke_end() {
    unsafe {
        ERASE_CUR = usize::MAX;
    }
}

/// 按时间顺序把「到本轮已画图元数 drawn 为止该生效的」擦除孔打上去，
/// 返回下一笔还没打孔的擦除下标。
///
/// 图元按顺序一个个画，画到第 drawn 个时，把 `after <= drawn` 的擦除记录
/// 依次打孔——也就是只擦它当时已经存在的那些图元。这样：
/// - 擦过的位置后面再画别的东西，新图形照常显示，不会是个透明洞；
/// - 撤销把旧图元恢复回来时，孔又会重新落回那些旧图元上。
pub(crate) unsafe fn punch_due_erasures(f: &Frame, bg: u32, mut ei: usize, drawn: usize) -> usize {
    let mut started = false;
    while ei < ERASURES.len() {
        if ERASURES[ei].after > drawn {
            break;
        }
        if !started {
            // GDI 的绘制是攒批的，直接改 DIB 像素之前必须先落盘
            f.flush();
            started = true;
        }
        apply_erase_one(f, bg, &ERASURES[ei]);
        ei += 1;
    }
    ei
}

/// 把一笔擦除笔画重放到帧缓冲上：沿路径打一串圆孔。
///
/// 直接改 DIB 像素：图元照常画出来，再把擦过的地方按背景色抹掉，
/// 于是「图元还在、只是看不见」——撤销时把这条记录去掉，内容自然回来。
pub(crate) unsafe fn apply_erase_one(f: &Frame, bg: u32, s: &EraseStroke) {
    let w = f.w as usize;
    let h = f.h as usize;
    let px = f.pixels();
    let rad = s.r;
    let rad2 = rad * rad;
    let step = (rad * 0.6).max(1.0);
    // 相邻两点之间线性插值，快速拖动也不会留下断续的圆点
    let mut prev: Option<(f32, f32)> = None;
    for &(x, y) in s.pts.iter() {
        if let Some((px0, py0)) = prev {
            let dx = x - px0;
            let dy = y - py0;
            let len = (dx * dx + dy * dy).sqrt();
            let n = (len / step).ceil() as i32;
            for i in 0..=n {
                let t = if n == 0 { 0.0 } else { i as f32 / n as f32 };
                punch(px, w, h, px0 + dx * t, py0 + dy * t, rad2, bg);
            }
        } else {
            punch(px, w, h, x, y, rad2, bg);
        }
        prev = Some((x, y));
    }
}

/// 在 (cx,cy) 画一个半径 r 的圆孔：圆内像素统一写成背景色
/// 把「当前这一笔擦除」里还没打进底图的点补进底图。
///
/// 返回 (这一笔总共已打进的点数, 本次新打孔的矩形)。擦除是「只增不改」的操作：
/// 孔一旦打上就不会被同一次操作里的后续点位撤销，所以可以增量打进底图，
/// 不需要像以前那样每帧把所有擦除记录整屏重放一遍。
pub(crate) unsafe fn punch_new_erase_points(
    b: &Frame,
    bg: u32,
) -> (usize, Option<(i32, i32, i32, i32)>) {
    if ERASE_CUR == usize::MAX {
        return (0, None);
    }
    let cur = match ERASURES.last() {
        Some(s) => s,
        None => return (0, None),
    };
    let total = cur.pts.len();
    let skip = ERASE_PUNCHED.min(total);
    if skip >= total {
        return (total, None);
    }
    let w = b.w as usize;
    let h = b.h as usize;
    let rad = cur.r;
    let rad2 = rad * rad;
    let step = (rad * 0.6).max(1.0);
    b.flush();
    let px = b.pixels();
    let mut prev: Option<(f32, f32)> = if skip > 0 {
        Some(cur.pts[skip - 1])
    } else {
        None
    };
    let (mut bx0, mut by0, mut bx1, mut by1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for &(x, y) in cur.pts[skip..].iter() {
        if let Some((x0, y0)) = prev {
            let dx = x - x0;
            let dy = y - y0;
            let len = (dx * dx + dy * dy).sqrt();
            let n = (len / step).ceil() as i32;
            for i in 0..=n {
                let t = if n == 0 { 0.0 } else { i as f32 / n as f32 };
                let (qx, qy) = (x0 + dx * t, y0 + dy * t);
                punch(px, w, h, qx, qy, rad2, bg);
                bx0 = bx0.min(qx);
                by0 = by0.min(qy);
                bx1 = bx1.max(qx);
                by1 = by1.max(qy);
            }
        } else {
            punch(px, w, h, x, y, rad2, bg);
            bx0 = bx0.min(x);
            by0 = by0.min(y);
            bx1 = bx1.max(x);
            by1 = by1.max(y);
        }
        prev = Some((x, y));
    }
    if bx0 > bx1 {
        return (total, None);
    }
    let pad = rad + 2.0;
    let x0 = (bx0 - pad).floor().max(0.0) as i32;
    let y0 = (by0 - pad).floor().max(0.0) as i32;
    let x1 = (bx1 + pad).ceil().min(b.w as f32) as i32;
    let y1 = (by1 + pad).ceil().min(b.h as f32) as i32;
    (total, Some((x0, y0, x1, y1)))
}

/// 在 (cx,cy) 画一个半径 r 的圆孔：圆内像素统一写成背景色。
///
/// 按行算「这一行圆内的 x 区间」后整段填充 —— 之前是逐像素判 `dx*dx+dy2<=r2`，
/// 一次擦除一笔要判几十万次乘法和比较，现在每行只算一次 sqrt + 一次 `fill`。
pub(crate) fn punch(px: &mut [u32], w: usize, h: usize, cx: f32, cy: f32, r2: f32, bg: u32) {
    let r = r2.sqrt();
    let y0 = (cy - r).floor().max(0.0) as usize;
    let y1 = ((cy + r).ceil() as i64).clamp(0, h as i64) as usize;
    for y in y0..y1 {
        let dy = y as f32 - cy;
        let dy2 = dy * dy;
        if dy2 > r2 {
            continue;
        }
        let half = (r2 - dy2).sqrt();
        let xa = (cx - half).ceil().max(0.0) as usize;
        let xb = ((cx + half).floor() as i64).clamp(0, w as i64) as usize;
        if xb <= xa {
            continue;
        }
        let base = y * w;
        px[base + xa..base + xb].fill(bg);
    }
}

