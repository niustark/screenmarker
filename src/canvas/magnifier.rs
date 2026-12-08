// canvas::magnifier —— 从 canvas.rs 拆出的 magnifier 部分。
use super::*;

// ---------- 放大镜的「底片」 ----------
/// 放大镜要显示「画布下面的真实画面」，而画布本身盖在上面。
/// 每次重绘都藏窗口再截图会闪，所以抓一张快照存着，之后取样都从它里面取。
///
/// 这里以前存的是**整屏**（3072×1728×4 ≈ 20MB），一点开放大镜就凭空多占
/// 20MB。现在只存「放大镜取样范围 + 一圈余量」那一块，默认半径下只有几百 KB。
pub struct SnapShot {
    pub data: Vec<u8>,
    pub w: i32,
    pub h: i32,
    /// 这块像素左上角在屏幕坐标系里的位置
    pub ox: i32,
    pub oy: i32,
}

pub(crate) static mut SNAP: *const SnapShot = ptr::null();
/// 上一次抓底片的时间（拖动途中限流用）
pub(crate) static mut SNAP_AT: Option<Instant> = None;
/// 防止 capture 内部的 hide/show 递归回到 show_canvas → capture
pub(crate) static mut IN_CAPTURE: bool = false;

/// 供 render.rs 取样。
///
/// 安全契约：返回值只在下一次 `set_snapshot` / `drop_snapshot` 之前有效，
/// 调用方必须在同一帧绘制内用完（解引用前先判空），不得跨帧保存。
/// 之所以给裸指针而不是 `&'static SnapShot`，是为了不在类型层面
/// 假装这张图是永久有效的——底片随时会在换屏、退出标注时被释放。
pub fn snapshot() -> *const SnapShot {
    unsafe { SNAP }
}

pub(crate) fn set_snapshot(v: SnapShot) {
    unsafe {
        // 底片只该由截图流程产出；别处替换说明有并发/重入路径
        if !IN_CAPTURE {
            crate::dbg::log("底片在截图流程之外被替换（可疑）");
        }
        if !SNAP.is_null() {
            drop(Box::from_raw(SNAP as *mut SnapShot));
        }
        SNAP = Box::into_raw(Box::new(v));
        SNAP_AT = Some(Instant::now());
    }
}

/// 放掉底片。只在「画布已经隐藏 / 图上已经没有放大镜」时调。
pub fn drop_snapshot() {
    unsafe {
        // 截图流程内部丢底片 = 抓完自己又扔掉，画面会空
        if IN_CAPTURE {
            crate::dbg::log("截图过程中丢弃底片（可疑）");
        }
        if !SNAP.is_null() {
            drop(Box::from_raw(SNAP as *mut SnapShot));
            SNAP = ptr::null();
        }
        SNAP_AT = None;
    }
}

/// 放大镜是否处于「按下拖动」中
pub(crate) static mut MAG_DRAG: bool = false;
/// 放大镜是否处于「拖圆周改半径」中
pub(crate) static mut MAG_RESIZE: bool = false;
/// 放大镜：默认半径、倍率区间、每格滚轮的乘性倍率
pub(crate) const MAG_DEFAULT: f32 = 120.0;
pub(crate) const MAG_MIN_R: f32 = 30.0;
pub(crate) const MAG_MAX_R: f32 = 600.0;
pub(crate) const MAG_ZOOM_MIN: f32 = 1.2;
pub(crate) const MAG_ZOOM_MAX: f32 = 8.0;
pub(crate) const MAG_ZOOM_STEP: f32 = 1.15;

/// 当前放大镜的取样几何：(圆心, 取样半径 = 半径 / 倍率)
pub(crate) fn magnifier_target() -> Option<(Point, f32)> {
    let sp = st_ptr();
    if sp.is_null() {
        return None;
    }
    let st = unsafe { (*sp).try_borrow().ok()? };
    let pick = unsafe { SELECTED }
        .filter(|i| matches!(st.shapes.get(*i), Some(Shape::Magnifier { .. })))
        .or_else(|| {
            st.shapes
                .iter()
                .rposition(|s| matches!(s, Shape::Magnifier { .. }))
        })?;
    match st.shapes.get(pick) {
        Some(Shape::Magnifier {
            center,
            radius,
            zoom,
        }) => Some((*center, (*radius / (*zoom).max(1.0)).max(4.0))),
        _ => None,
    }
}

/// 把新抓的图跟旧底片重叠的部分用旧底片盖回去。
///
/// 不藏画布直接抓，会把画布上的东西一起截进来（尤其是镜内我们自己的放大图，
/// 叠起来会变成「镜子里套镜子」）。旧底片是当初藏起画布抓的干净内容，
/// 又是同一套屏幕绝对坐标，所以重叠处逐行 memcpy 就是真实像素。
/// 只有「镜内要显示的那一小块」必须干净——外围脏一点无所谓（那部分本来也用不到）。
pub(crate) unsafe fn patch_with_old(data: &mut [u8], w: i32, h: i32, ox: i32, oy: i32) {
    if SNAP.is_null() || w <= 0 || h <= 0 {
        return;
    }
    let old = &*SNAP;
    let ix0 = ox.max(old.ox);
    let iy0 = oy.max(old.oy);
    let ix1 = (ox + w).min(old.ox + old.w);
    let iy1 = (oy + h).min(old.oy + old.h);
    if ix1 <= ix0 || iy1 <= iy0 {
        return;
    }
    let bpp = 4usize;
    let row_bytes = (ix1 - ix0) as usize * bpp;
    let need_len = (w as usize) * (h as usize) * bpp;
    if data.len() < need_len || old.data.len() < (old.w as usize) * (old.h as usize) * bpp {
        return;
    }
    for y in iy0..iy1 {
        let d = ((y - oy) as usize * w as usize + (ix0 - ox) as usize) * bpp;
        let s = ((y - old.oy) as usize * old.w as usize + (ix0 - old.ox) as usize) * bpp;
        data[d..d + row_bytes].copy_from_slice(&old.data[s..s + row_bytes]);
    }
}

/// 抓圆心附近的一块当底片。
///
/// 老底片还盖得住「镜内要显示的那一小块」时，**不藏画布**直接抓，
/// 再用旧底片把脏掉的部分补回来 —— 藏一次画布就是整层闪一下，
/// 拖动途中按 10Hz 补抓就会变成用户看到的频闪。
/// 只有超出旧底片覆盖范围才退回「藏画布 → 截图 → 显画布」的老办法。
/// need = 取样半径 + 余量，实际抓 2*need 见方，并夹在屏幕内。
pub(crate) fn capture_snapshot_near(center: Point, need: f32, sample: f32) {
    unsafe {
        // show_canvas 里也会调 ensure，这里必须挡住递归
        if IN_CAPTURE {
            return;
        }
        let h = hwnd_of();
        if h.is_invalid() {
            return;
        }
        let (_, _, sw, sh) = screen_bounds();
        let x0 = ((center.x - need).floor() as i32).clamp(0, (sw - 1).max(0));
        let y0 = ((center.y - need).floor() as i32).clamp(0, (sh - 1).max(0));
        let x1 = ((center.x + need).ceil() as i32).clamp(x0 + 1, sw);
        let y1 = ((center.y + need).ceil() as i32).clamp(y0 + 1, sh);

        // 旧底片盖不盖得住「镜内要显示的那一小块」（圆心 ± 取样半径）？
        // 盖得住就可以不藏画布抓 —— 脏的那块能用旧底片补回真实像素。
        let clean_cover = {
            if SNAP.is_null() {
                false
            } else {
                let s = &*SNAP;
                let r = sample + 24.0;
                let cx0 = (center.x - r).floor() as i32;
                let cy0 = (center.y - r).floor() as i32;
                let cx1 = (center.x + r).ceil() as i32;
                let cy1 = (center.y + r).ceil() as i32;
                s.ox <= cx0 && s.oy <= cy0 && s.ox + s.w >= cx1 && s.oy + s.h >= cy1
            }
        };

        IN_CAPTURE = true;
        if clean_cover {
            // 不藏画布：省掉「整层闪一下」，拖动补抓也就没有频闪了
            if let Some((mut data, w, hh)) = capture_client(x0, y0, x1 - x0, y1 - y0) {
                patch_with_old(&mut data, w, hh, x0, y0);
                set_snapshot(SnapShot {
                    data,
                    w,
                    h: hh,
                    ox: x0,
                    oy: y0,
                });
                crate::dbg::logf!("放大镜底片(免藏) {w}x{hh} @({x0},{y0})");
            }
        } else {
            hide_canvas(h);
            let cap = capture_client(x0, y0, x1 - x0, y1 - y0);
            if let Some((data, w, hh)) = cap {
                set_snapshot(SnapShot {
                    data,
                    w,
                    h: hh,
                    ox: x0,
                    oy: y0,
                });
                crate::dbg::logf!("放大镜底片(藏画布) {w}x{hh} @({x0},{y0})");
            }
            // 底片先存好再显示画布，否则 show_canvas 里的重绘取不到样
            show_canvas(h);
        }
        IN_CAPTURE = false;
    }
}

/// 检查放大镜底片够不够用，不够就补抓。
///
/// force=true 无条件重抓（新建 / 移动 / 缩放 / 调倍率之后）；
/// 否则只在「现有底片没盖住取样范围」时才抓，而且拖动途中限流 120ms，
/// 避免每一帧都藏一次画布。
pub fn ensure_magnifier_snapshot(force: bool) {
    let Some((center, half)) = magnifier_target() else {
        return;
    };
    // 余量：底片是「屏幕绝对坐标」，只要盖得住，拖动时镜内画面就是实时的
    // （圆心一动，取样框就在底片上跟着挪，不需要重抓）。
    // 所以余量给足 —— 默认档位也能覆盖 500 多像素的拖动，
    // 最大 1200×1200 像素（≈5.5MB），比原来的整屏 20MB 还是小得多。
    let pad = (half * 1.2).clamp(500.0, 600.0);
    let need = (half + pad).min(600.0).max(half);
    unsafe {
        if !force {
            // 拖动途中补抓要限流：一次补抓 = 藏画布 + GetDIBits + 重绘，
            // 每帧都来必然卡顿。80ms 大约 12fps，画面跟手但不至于抖。
            if let Some(t) = SNAP_AT {
                if t.elapsed().as_millis() < 80 {
                    return;
                }
            }
        }
        let covered = if SNAP.is_null() {
            false
        } else {
            let s = &*SNAP;
            let x0 = (center.x - need).floor() as i32;
            let y0 = (center.y - need).floor() as i32;
            let x1 = (center.x + need).ceil() as i32;
            let y1 = (center.y + need).ceil() as i32;
            s.ox <= x0 && s.oy <= y0 && s.ox + s.w >= x1 && s.oy + s.h >= y1
        };
        if covered && !force {
            return;
        }
    }
    capture_snapshot_near(center, need, half);
}

/// 滚轮调放大倍率：优先选中的那个，没选中就最后一个
/// 滚轮调放大镜的取景范围（半径）。倍率另由 Ctrl+滚轮调（zoom_magnifier）。
pub fn resize_magnifier(up: bool) {
    let sp = st_ptr();
    if sp.is_null() {
        return;
    }
    if !mark_wheel_if(|s| matches!(s, Shape::Magnifier { .. })) {
        return;
    }
    let mut changed = false;
    {
        let mut st = unsafe { (*sp).borrow_mut() };
        let sel = unsafe { SELECTED }
            .filter(|i| matches!(st.shapes.get(*i), Some(Shape::Magnifier { .. })));
        let idx = sel.or_else(|| {
            st.shapes
                .iter()
                .rposition(|s| matches!(s, Shape::Magnifier { .. }))
        });
        if let Some(i) = idx {
            if let Some(Shape::Magnifier { radius, .. }) = st.shapes.get_mut(i) {
                let k = if up { 1.10 } else { 1.0 / 1.10 };
                *radius = (*radius * k).clamp(MAG_MIN_R, MAG_MAX_R);
                crate::dbg::logf!("滚轮 放大半径 r={:.0}", radius);
                changed = true;
            }
        }
    }
    if changed {
        // 半径变了 → 取样范围也变了，底片按新范围重抓
        ensure_magnifier_snapshot(true);
        repaint_global();
    }
}

/// 滚轮调放大镜的放大倍率（Ctrl + 滚轮）
pub fn zoom_magnifier(up: bool) {
    let sp = st_ptr();
    if sp.is_null() {
        return;
    }
    if !mark_wheel_if(|s| matches!(s, Shape::Magnifier { .. })) {
        return;
    }
    let mut changed = false;
    {
        let mut st = unsafe { (*sp).borrow_mut() };
        let sel = unsafe { SELECTED }
            .filter(|i| matches!(st.shapes.get(*i), Some(Shape::Magnifier { .. })));
        let idx = sel.or_else(|| {
            st.shapes
                .iter()
                .rposition(|s| matches!(s, Shape::Magnifier { .. }))
        });
        if let Some(i) = idx {
            if let Some(Shape::Magnifier { zoom, .. }) = st.shapes.get_mut(i) {
                let k = if up { MAG_ZOOM_STEP } else { 1.0 / MAG_ZOOM_STEP };
                *zoom = (*zoom * k).clamp(MAG_ZOOM_MIN, MAG_ZOOM_MAX);
                crate::dbg::logf!("滚轮 放大倍率 z={:.2}", zoom);
                changed = true;
            }
        }
    }
    if changed {
        // 倍率变了 → 取样范围跟着变，底片重抓
        ensure_magnifier_snapshot(true);
        repaint_global();
    }
}
