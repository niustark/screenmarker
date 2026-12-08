// toolbar::paint —— 从 toolbar.rs 拆出的 paint 部分。
use super::*;

// 4 倍超采样位图缓存。WM_PAINT 每次都 CreateCompatibleBitmap(w*4,h*4)
// 会反复分配/释放好几 MB；窗口尺寸不变时（展开/收纳切换时才变）直接复用。
pub(crate) static mut SS_DC: isize = 0;
pub(crate) static mut SS_BMP: isize = 0;
pub(crate) static mut SS_OLD: isize = 0;
pub(crate) static mut SS_W: i32 = 0;
pub(crate) static mut SS_H: i32 = 0;
pub(crate) unsafe fn ss_release() {
    if SS_DC != 0 {
        SelectObject(
            HDC(SS_DC as *mut core::ffi::c_void),
            HGDIOBJ(SS_OLD as *mut core::ffi::c_void),
        );
        DeleteObject(HGDIOBJ(SS_BMP as *mut core::ffi::c_void));
        DeleteDC(HDC(SS_DC as *mut core::ffi::c_void));
        SS_DC = 0;
        SS_BMP = 0;
        SS_OLD = 0;
        SS_W = 0;
        SS_H = 0;
    }
}

/// 取得（必要时重建）超采样用的内存 DC
pub(crate) unsafe fn ss_surface(hdc: HDC, w: i32, h: i32) -> HDC {
    if SS_DC == 0 || SS_W != w || SS_H != h {
        ss_release();
        let mdc = CreateCompatibleDC(hdc);
        let bmp = CreateCompatibleBitmap(hdc, w, h);
        let old = SelectObject(mdc, HGDIOBJ(bmp.0));
        SS_DC = mdc.0 as isize;
        SS_BMP = bmp.0 as isize;
        SS_OLD = old.0 as isize;
        SS_W = w;
        SS_H = h;
    }
    HDC(SS_DC as *mut core::ffi::c_void)
}
/// PixPin 风格的圆角小瓷砖：填充 + 描边，圆角随缩放。
/// 在 4 倍超采样位图上作画，线宽/圆角都乘 s。
pub(crate) unsafe fn round_tile(
    hdc: HDC,
    r: RECT,
    fill: COLORREF,
    border: COLORREF,
    border_w: f32,
    radius: f32,
    s: f32,
) {
    let pen = CreatePen(PS_SOLID, ((border_w * s) as i32).max(1), border);
    let brush = CreateSolidBrush(fill);
    let op = SelectObject(hdc, HGDIOBJ(pen.0));
    let ob = SelectObject(hdc, HGDIOBJ(brush.0));
    let rad = ((radius * s) as i32).max(2);
    RoundRect(hdc, r.left, r.top, r.right + 1, r.bottom + 1, rad, rad);
    SelectObject(hdc, ob);
    SelectObject(hdc, op);
    DeleteObject(HGDIOBJ(pen.0));
    DeleteObject(HGDIOBJ(brush.0));
}

/// 只描一圈圆角边框、不填充内部（面板用了渐变，不能再被实心圆角矩形盖掉）。
pub(crate) unsafe fn round_outline(hdc: HDC, r: RECT, border: COLORREF, border_w: f32, radius: f32, s: f32) {
    let pen = CreatePen(PS_SOLID, ((border_w * s) as i32).max(1), border);
    let op = SelectObject(hdc, HGDIOBJ(pen.0));
    // NULL_BRUSH 让 RoundRect 只画笔、不填色
    let ob = SelectObject(hdc, GetStockObject(NULL_BRUSH));
    let rad = ((radius * s) as i32).max(2);
    RoundRect(hdc, r.left, r.top, r.right + 1, r.bottom + 1, rad, rad);
    SelectObject(hdc, ob);
    SelectObject(hdc, op);
    DeleteObject(HGDIOBJ(pen.0));
}

/// 实心圆点（画小红点用；不描边，避免超采样下出现一圈灰边）
pub(crate) unsafe fn solid_circle(hdc: HDC, cx: i32, cy: i32, d: i32, col: COLORREF) {
    let br = CreateSolidBrush(col);
    let ob = SelectObject(hdc, HGDIOBJ(br.0));
    let op = SelectObject(hdc, GetStockObject(NULL_PEN));
    let r = (d / 2).max(1);
    let _ = Ellipse(hdc, cx - r, cy - r, cx + r, cy + r);
    SelectObject(hdc, op);
    SelectObject(hdc, ob);
    DeleteObject(HGDIOBJ(br.0));
}

/// 清屏？不——这是「有新版本」的小红点。
/// 收纳态下这是唯一的新版本提示：点主图标展开就能看到完整横幅。
/// 位置放在整个小方块的右上角（而不是图标里的右上角）：铅笔图标本身
/// 右上方就有浅色橡皮头，红点画在图标上会糊成一团看不出来。
pub(crate) unsafe fn draw_update_dot(hdc: HDC, rc: RECT, s: f32) {
    let ring = (3.0 * s) as i32;
    let d = (10.0 * s).max(7.0 * s) as i32;
    let cx = rc.right - (9.0 * s) as i32;
    let cy = rc.top + (9.0 * s) as i32;
    // 先垫一圈白，红点落在图标 / 圆角边上时才有边界
    solid_circle(hdc, cx, cy, d + ring * 2, c(0xFF, 0xFF, 0xFF));
    solid_circle(hdc, cx, cy, d, accent());
}

/// 「发现新版本」横幅：浅红底 + 品牌红文字，整条可点
pub(crate) unsafe fn draw_update_banner(hdc: HDC, r: RECT, s: f32) {
    round_tile(hdc, r, c(0xFF, 0xF3, 0xF2), c(0xFF, 0xCB, 0xC9), 1.0, 8.0, s);
    let text = match crate::update::banner_text() {
        Some(t) => t,
        None => return,
    };
    let px = ((r.bottom - r.top) as f32 * 0.56).max(9.0 * s);
    let font = CreateFontW(
        -(px as i32).max(9),
        0,
        0,
        0,
        600,
        0,
        0,
        0,
        DEFAULT_CHARSET.0 as u32,
        0,
        0,
        0,
        0,
        w!("Microsoft YaHei"),
    );
    let old_font = SelectObject(hdc, HGDIOBJ(font.0));
    SetBkMode(hdc, TRANSPARENT);
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0);
    let mut rr = r;
    SetTextColor(hdc, accent());
    DrawTextW(
        hdc,
        &mut wide,
        &mut rr,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
    );
    SelectObject(hdc, old_font);
    DeleteObject(HGDIOBJ(font.0));
}

/// 面板背景：官网同款 #fbfcfe → #eef1f6 竖向渐变。
/// GDI 没有跨设备的渐变画笔，用若干条纯色横带拼接；因为是画在 4x 超采样
/// 位图上再缩回来的，色带边界会被平均掉，看不出台阶。
pub(crate) unsafe fn panel_gradient(hdc: HDC, rc: RECT, s: f32) {
    let total = (rc.bottom - rc.top).max(1);
    let bands = ((total as f32 / (4.0 * s)).ceil() as i32).clamp(12, 64);
    for i in 0..bands {
        let t = (i as f32 + 0.5) / bands as f32;
        let col = c(
            lerp_u8(PANEL_TOP.0, PANEL_BOTTOM.0, t),
            lerp_u8(PANEL_TOP.1, PANEL_BOTTOM.1, t),
            lerp_u8(PANEL_TOP.2, PANEL_BOTTOM.2, t),
        );
        let ya = rc.top + total * i / bands;
        let yb = rc.top + total * (i + 1) / bands;
        let br = CreateSolidBrush(col);
        FillRect(hdc, &rect(rc.left, ya, rc.right - rc.left, (yb - ya).max(1)), br);
        DeleteObject(HGDIOBJ(br.0));
    }
}

/// 按钮瓷砖（对齐官网 replica）：
///   普通  = 白底 + 浅灰细边
///   悬停  = 白底 + 红边（图标也转红）
///   选中  = 实心红底 + 同色红边 + 下方一层淡红投影，图标改白色
pub(crate) unsafe fn button_bg(hdc: HDC, r: RECT, active: bool, hovered: bool, s_: f32) {
    let red = accent();
    if active {
        let off = (2.0 * s_) as i32;
        let sh = rect(r.left, r.top + off, r.right - r.left, r.bottom - r.top);
        round_tile(hdc, sh, c(0xFF, 0xDD, 0xDE), c(0xFF, 0xDD, 0xDE), 1.0, 8.0, s_);
        round_tile(hdc, r, red, red, 1.0, 8.0, s_);
    } else if hovered {
        round_tile(hdc, r, c(0xFF, 0xFF, 0xFF), red, 1.5, 8.0, s_);
    } else {
        round_tile(hdc, r, c(0xFF, 0xFF, 0xFF), c(0xD9, 0xDD, 0xE2), 1.0, 8.0, s_);
    }
}

/// 图标在该按钮里占的正方形区域
pub(crate) fn icon_rect(r: RECT, s: f32) -> RECT {
    let inset = (ICON_INSET * s) as i32;
    rect(
        r.left + inset,
        r.top + inset,
        (r.right - r.left) - inset * 2,
        (r.bottom - r.top) - inset * 2,
    )
}

/// 线宽预览：一条当前粗细、当前颜色的线（滚轮改粗细后立刻能看到效果）。
/// PixPin 风格：不铺灰底，就是一条线，干干净净。
pub(crate) unsafe fn draw_width_preview(hdc: HDC, r: RECT, width: f32, color: Color, s: f32) {
    let cy = (r.top + r.bottom) / 2;
    // 线横跨整个预览格，左右不留空白（用户要求占满）
    let pad = (2.0 * s) as i32;
    // 预览格高度有限，直接按真实线宽画到 40 会撑成"药丸"，
    // 这里压到 0.55 倍：仍然单调地反映粗细，又不会顶满格子
    let max_pw = (r.bottom - r.top - (6.0 * s) as i32).max(1);
    let pw = ((width * s * 0.55) as i32).clamp(1, max_pw);

    // 白色（近白）线在白瓷砖上会完全消失：先画一条稍粗的灰衬底线，
    // 再把真实颜色的线压在上层，白线就有了深色轮廓，仍能看出选的是白色。
    if is_pale(color) {
        let halo = CreatePen(
            PS_SOLID,
            pw + ((2.0 * s) as i32).max(2),
            ink_shadow(),
        );
        let oh = SelectObject(hdc, HGDIOBJ(halo.0));
        MoveToEx(hdc, r.left + pad, cy, None);
        LineTo(hdc, r.right - pad, cy);
        SelectObject(hdc, oh);
        DeleteObject(HGDIOBJ(halo.0));
    }

    let pen = CreatePen(PS_SOLID, pw, c(color.red(), color.green(), color.blue()));
    let old = SelectObject(hdc, HGDIOBJ(pen.0));
    MoveToEx(hdc, r.left + pad, cy, None);
    LineTo(hdc, r.right - pad, cy);
    SelectObject(hdc, old);
    DeleteObject(HGDIOBJ(pen.0));
}

/// 文字工具下的预览格：显示一个「A」，字号跟着滑块走，
/// 这样拖动滑块能直接看出字号变化（不再只看到一条粗细线，看不出跟文字的关系）
pub(crate) unsafe fn draw_text_preview(hdc: HDC, r: RECT, font_size: f32, color: Color, s: f32) {
    let cell = (r.bottom - r.top) as f32;
    let t = ((font_size - 16.0) / (160.0 - 16.0)).clamp(0.0, 1.0);
    let px = (cell * (0.40 + 0.52 * t)).max(9.0 * s);
    let font = CreateFontW(
        -(px as i32).max(8),
        0,
        0,
        0,
        700,
        0,
        0,
        0,
        DEFAULT_CHARSET.0 as u32,
        0,
        0,
        0,
        0,
        w!("Microsoft YaHei"),
    );
    let old_font = SelectObject(hdc, HGDIOBJ(font.0));
    SetBkMode(hdc, TRANSPARENT);
    let mut wide: Vec<u16> = "A".encode_utf16().collect();
    wide.push(0);
    let flags = DT_CENTER | DT_VCENTER | DT_SINGLELINE;
    // 白色「A」在白底上看不见：先偏移一点画一层灰影，再叠上真实颜色
    if is_pale(color) {
        let d = (1.4 * s) as i32;
        let mut shade = rect(r.left + d, r.top + d, r.right - r.left, r.bottom - r.top);
        SetTextColor(hdc, ink_shadow());
        DrawTextW(hdc, &mut wide, &mut shade, flags);
    }
    SetTextColor(hdc, c(color.red(), color.green(), color.blue()));
    let mut rr = r;
    DrawTextW(hdc, &mut wide, &mut rr, flags);
    SelectObject(hdc, old_font);
    DeleteObject(HGDIOBJ(font.0));
}

/// 滑块轨道的左右端点（避开两端留白）。
/// pad 取圆点半径即可：圆点直径约 13*s，在轨道两端时只需让出一半多一点，
/// 不必像以前那样让出半个控件高度（那会在轨道两端留下大段空白）。
pub(crate) fn slider_span(r: RECT, s: f32) -> (i32, i32) {
    let pad = (7.0 * s) as i32;
    (r.left + pad, r.right - pad)
}

/// 粗细 / 字号滑块：左侧填充到当前值（用当前颜色），右端一个白色圆点。
/// PixPin 风格：不铺底，只有一条细轨道。
pub(crate) unsafe fn draw_slider(hdc: HDC, r: RECT, width: f32, color: Color, s: f32) {
    let (x0, x1) = slider_span(r, s);
    let cy = (r.top + r.bottom) / 2;
    let th = ((4.0 * s) as i32).max(2);
    let t = ((width - W_MIN) / (W_MAX - W_MIN)).clamp(0.0, 1.0);
    let kx = x0 + (((x1 - x0) as f32) * t) as i32;
    let col = c(color.red(), color.green(), color.blue());
    let pale = is_pale(color);

    // 白色填充段在白瓷砖上会消失：先给整条轨道铺一层稍厚的灰衬底，
    // 白色段压在浅灰轨道上就能分辨出来。
    if pale {
        let halo = CreateSolidBrush(c(0xA8, 0xAE, 0xB6));
        let d = ((1.0 * s) as i32).max(1);
        FillRect(
            hdc,
            &rect(x0 - d, cy - th / 2 - d, (x1 - x0).max(1) + d * 2, th + d * 2),
            halo,
        );
        DeleteObject(HGDIOBJ(halo.0));
    }

    // 轨道底色
    let track = CreateSolidBrush(c(0xDC, 0xDF, 0xE4));
    FillRect(hdc, &rect(x0, cy - th / 2, (x1 - x0).max(1), th), track);
    DeleteObject(HGDIOBJ(track.0));

    // 已选中部分：当前颜色
    if kx > x0 {
        let fg = CreateSolidBrush(col);
        FillRect(hdc, &rect(x0, cy - th / 2, kx - x0, th), fg);
        DeleteObject(HGDIOBJ(fg.0));
    }

    // 圆点：白底 + 当前颜色描边（白色时改用灰描边，否则圆点会消失）
    let knob = ((13.0 * s) as i32).max(8);
    let white = CreateSolidBrush(c(0xFF, 0xFF, 0xFF));
    let ring = if pale { ink_shadow() } else { col };
    let pen = CreatePen(PS_SOLID, ((2.0 * s) as i32).max(1), ring);
    let ob = SelectObject(hdc, HGDIOBJ(white.0));
    let op = SelectObject(hdc, HGDIOBJ(pen.0));
    Ellipse(hdc, kx - knob / 2, cy - knob / 2, kx + knob / 2, cy + knob / 2);
    SelectObject(hdc, op);
    SelectObject(hdc, ob);
    DeleteObject(HGDIOBJ(white.0));
    DeleteObject(HGDIOBJ(pen.0));
}

/// 把鼠标 x 映射成线宽，并立刻重绘画布与工具条
pub(crate) unsafe fn slider_apply(hwnd: HWND, r: RECT, x: i32, state_ptr: *const RefCell<AppState>) {
    if state_ptr.is_null() {
        return;
    }
    let (x0, x1) = slider_span(r, SCALE);
    let span = (x1 - x0).max(1);
    let t = ((x - x0) as f32 / span as f32).clamp(0.0, 1.0);
    // 拖动一路滑过去只算一步（700ms 窗口内合并），松手后再拖就是新的一步
    canvas::mark_style();
    {
        let mut st = (*state_ptr).borrow_mut();
        st.width = (W_MIN + t * (W_MAX - W_MIN)).clamp(W_MIN, W_MAX);
    }
    canvas::sync_watermark();
    canvas::sync_text();
    canvas::sync_number();
    canvas::request_repaint_global();
    InvalidateRect(hwnd, None, true);
}

pub(crate) unsafe fn draw_swatch(hdc: HDC, r: RECT, color: Color, selected: bool, s: f32) {
    // 官网同款：选中时在色块外围套一圈 2px 红环，色块本身留 2px 白边
    // 把红环和填充色隔开（不然「选中红色」会红成一片，看不出来）。
    let fill = COLORREF(
        ((color.blue() as u32) << 16) | ((color.green() as u32) << 8) | color.red() as u32,
    );
    if selected {
        let g = (2.0 * s) as i32;
        let ring = rect(
            r.left - g,
            r.top - g,
            (r.right - r.left) + 2 * g,
            (r.bottom - r.top) + 2 * g,
        );
        let red = accent();
        round_tile(hdc, ring, red, red, 1.0, 8.0, s);
        round_tile(hdc, r, fill, c(0xFF, 0xFF, 0xFF), 2.0, 6.0, s);
    } else {
        round_tile(hdc, r, fill, c(0xB7, 0xBC, 0xC3), 1.0, 6.0, s);
    }
}

/// 画一支斜放的红底铅笔当主图标
pub(crate) unsafe fn draw_pencil(hdc: HDC, r: RECT, s: f32) {
    let cx = (r.left + r.right) as f32 / 2.0;
    let cy = (r.top + r.bottom) as f32 / 2.0;
    let u = ((r.right - r.left) as f32 * 0.62).max(14.0);

    // 45° 方向向量（朝右上方）
    let ang = -std::f32::consts::FRAC_PI_4;
    let (dx, dy) = (ang.cos(), ang.sin());
    let (px, py) = (-dy, dx);
    let len = u;
    let half = u * 0.19;
    let tip = u * 0.42;
    // 笔尖是往 -len/2 方向多伸出去一截的（tip），整个图形的视觉中心因此
    // 沿轴偏了 -tip/2。这里补回 +tip/2，图标才真正落在按钮正中；
    // 否则收纳态（图标更大）和展开态（图标更小）的画法会让它上下"跳"。
    let cx = cx + dx * (tip * 0.5);
    let cy = cy + dy * (tip * 0.5);

    let at = |a: f32, b: f32| POINT {
        x: (cx + dx * a + px * b) as i32,
        y: (cy + dy * a + py * b) as i32,
    };

    // 笔身
    let body = [
        at(-len / 2.0, -half),
        at(len / 2.0 - tip, -half),
        at(len / 2.0 - tip, half),
        at(-len / 2.0, half),
    ];
    // 红色笔身
    let red = CreateSolidBrush(c(0xFF, 0x4D, 0x4F));
    let old = SelectObject(hdc, HGDIOBJ(red.0));
    let op = SelectObject(hdc, GetStockObject(NULL_PEN));
    Polygon(hdc, &body);
    SelectObject(hdc, op);

    // 深色笔尖
    let tip_tri = [
        at(-len / 2.0, -half),
        at(-len / 2.0, half),
        at(-len / 2.0 - tip, 0.0),
    ];
    let dark = CreateSolidBrush(c(0x2B, 0x2B, 0x2B));
    SelectObject(hdc, HGDIOBJ(dark.0));
    Polygon(hdc, &tip_tri);

    // 浅色橡皮头
    let cap = [
        at(len / 2.0 - tip, -half),
        at(len / 2.0, -half),
        at(len / 2.0, half),
        at(len / 2.0 - tip, half),
    ];
    let light = CreateSolidBrush(c(0xF2, 0xC4, 0xC8));
    SelectObject(hdc, HGDIOBJ(light.0));
    Polygon(hdc, &cap);

    SelectObject(hdc, old);
    DeleteObject(HGDIOBJ(red.0));
    DeleteObject(HGDIOBJ(dark.0));
    DeleteObject(HGDIOBJ(light.0));
    let _ = s;
}

/// 按给定缩放比把整个工具条画到 hdc 上（4 倍超采样时 s = SCALE * 4）
pub(crate) unsafe fn paint_content(
    hdc: HDC,
    rc: RECT,
    s: f32,
    state_ptr: *const RefCell<AppState>,
) {
    // 展开态用官网同款浅渐变面板；收纳态仍是原来的白底小方块，
    // 免得半透明铅笔图标背后突然多出一块渐变色。
    if EXPANDED {
        panel_gradient(hdc, rc, s);
    } else {
        let bg = CreateSolidBrush(c(0xFF, 0xFF, 0xFF));
        FillRect(hdc, &rc, bg);
        DeleteObject(HGDIOBJ(bg.0));
    }

    // 面板整体一圈细边框：浅色背景下让工具条有个清晰的外轮廓
    let border_r = rect(
        rc.left + (s as i32),
        rc.top + (s as i32),
        (rc.right - rc.left) - (s as i32) * 2,
        (rc.bottom - rc.top) - (s as i32) * 2,
    );
    if EXPANDED {
        round_outline(hdc, border_r, c(PANEL_LINE.0, PANEL_LINE.1, PANEL_LINE.2), 1.0, 14.0, s);
    } else {
        round_tile(hdc, border_r, c(0xFF, 0xFF, 0xFF), c(0xDD, 0xE0, 0xE5), 1.0, 14.0, s);
    }

    if !EXPANDED {
        // 收纳态：把主图标画在一个「和展开态按钮同样大」的居中方块里。
        // 之前是直接铺满整个收纳窗口，图标比展开态大一圈，切换时看着像往下跳。
        let side = (BTN * s) as i32;
        let w = rc.right - rc.left;
        let h = rc.bottom - rc.top;
        let side = side.min(w).min(h);
        let r = rect((w - side) / 2, (h - side) / 2, side, side);
        draw_pencil(hdc, r, s);
        if crate::update::has_update() {
            draw_update_dot(hdc, rc, s);
        }
        return;
    }

    let items = &layout_cached(s).items;
    let st = if state_ptr.is_null() {
        None
    } else {
        Some((*state_ptr).borrow())
    };
    let tool = st.as_ref().map(|x| x.tool).unwrap_or(Tool::None);
    let color = st.as_ref().map(|x| x.color).unwrap_or(PALETTE[0]);
    let width = st.as_ref().map(|x| x.width).unwrap_or(4.0);
    drop(st);
    let ctx = PaintCtx { tool, color, width };

    for (idx, &(r, act)) in items.iter().enumerate() {
        let hov = HOVER_IDX == idx as i32 && EXPANDED;
        paint_item(hdc, s, r, act, idx, hov, &ctx);
    }
}

/// 画一个按钮 / 色块 / 滑块格。悬停态由调用方给 hov 参数决定，
/// 这样「鼠标换格」时只需要重画两格，不用整块面板重新光栅化。
pub(crate) unsafe fn paint_item(
    hdc: HDC,
    s: f32,
    r: RECT,
    act: Action,
    idx: usize,
    hov: bool,
    ctx: &PaintCtx,
) {
    let tool = ctx.tool;
    let color = ctx.color;
    let width = ctx.width;
    {
        match act {
            Action::Tool(t) => {
                let on = t == tool;
                button_bg(hdc, r, on, hov, s);
                // 红底上必须换白图标；悬停（未选中）则把深灰图标转成品牌红。
                let ink = if on {
                    icons::ACTIVE_ON
                } else if hov {
                    icons::ACTIVE
                } else {
                    icons::NORMAL
                };
                icons::draw_tool_icon(hdc, icon_rect(r, s), t, ink);
            }
            Action::Main => draw_pencil(hdc, r, s),
            Action::Update => draw_update_banner(hdc, r, s),
            Action::ColorIdx(i) => draw_swatch(hdc, r, PALETTE[i], PALETTE[i] == color, s),
            Action::WidthPreview => {
                if tool == Tool::Text {
                    draw_text_preview(hdc, r, canvas::text_size(width), color, s)
                } else {
                    draw_width_preview(hdc, r, width, color, s)
                }
            }
            Action::Slider => draw_slider(hdc, r, width, color, s),
            Action::Separator => {
                let pen = CreatePen(PS_SOLID, ((1.0 * s) as i32).max(1), c(0xDC, 0xDF, 0xE4));
                let old = SelectObject(hdc, HGDIOBJ(pen.0));
                let cx = (r.left + r.right) / 2;
                MoveToEx(hdc, cx, r.top, None);
                LineTo(hdc, cx, r.bottom);
                SelectObject(hdc, old);
                DeleteObject(HGDIOBJ(pen.0));
            }
            Action::Undo => {
                button_bg(hdc, r, false, hov, s);
                // 没有可撤销的步骤时画成浅灰，点一下也不会误以为按钮坏了
                let ink = if !crate::history::can_undo() {
                    (0xC4, 0xC9, 0xD0)
                } else if hov {
                    icons::ACTIVE
                } else {
                    icons::NORMAL
                };
                icons::draw_undo(hdc, icon_rect(r, s), ink);
            }
            Action::Redo => {
                button_bg(hdc, r, false, hov, s);
                let ink = if !crate::history::can_redo() {
                    (0xC4, 0xC9, 0xD0)
                } else if hov {
                    icons::ACTIVE
                } else {
                    icons::NORMAL
                };
                icons::draw_redo(hdc, icon_rect(r, s), ink);
            }
            Action::Clear => {
                button_bg(hdc, r, false, hov, s);
                icons::draw_clear(
                    hdc,
                    icon_rect(r, s),
                    if hov { icons::ACTIVE } else { icons::NORMAL },
                );
            }
        }
    }
    let _ = idx;
}

/// 画面板内容时那几个「随状态变」的参数
#[derive(Clone, Copy)]
pub(crate) struct PaintCtx {
    tool: Tool,
    color: Color,
    width: f32,
}

/// 只重画光标刚进入 / 刚离开的那几格：把该矩形下的面板底重铺一遍，
/// 再画按钮本身。这样鼠标在按钮之间移动时不必整块 3x 超采样重光栅化。
pub(crate) unsafe fn repaint_cells(
    mdc: HDC,
    rc: RECT,
    s: f32,
    state_ptr: *const RefCell<AppState>,
    cells: &[i32],
) {
    let items = &layout_cached(s).items;
    let st = if state_ptr.is_null() {
        None
    } else {
        Some((*state_ptr).borrow())
    };
    let ctx = PaintCtx {
        tool: st.as_ref().map(|x| x.tool).unwrap_or(Tool::None),
        color: st.as_ref().map(|x| x.color).unwrap_or(PALETTE[0]),
        width: st.as_ref().map(|x| x.width).unwrap_or(4.0),
    };
    drop(st);
    let pad = (3.0 * s) as i32;
    for &ci in cells {
        if ci < 0 {
            continue;
        }
        let &(r, act) = match items.get(ci as usize) {
            Some(x) => x,
            None => continue,
        };
        let save = SaveDC(mdc);
        let _ = IntersectClipRect(
            mdc,
            (r.left - pad).max(rc.left),
            (r.top - pad).max(rc.top),
            (r.right + pad).min(rc.right),
            (r.bottom + pad).min(rc.bottom),
        );
        // 先还原这块下面的渐变底（panel_gradient 仍按整块 rc 算色带，只是被裁着画）
        panel_gradient(mdc, rc, s);
        paint_item(mdc, s, r, act, ci as usize, HOVER_IDX == ci, &ctx);
        RestoreDC(mdc, save);
    }
}

/// 给工具条套一个圆角窗口区域（不套的话四角是老式的直角）
pub(crate) unsafe fn apply_round_region(hwnd: HWND, w: i32, h: i32) {
    // 弧度对齐 WorkBuddy 那种面板圆角：视觉半径约 14px(96dpi)，
    // 但不能超过短边的一半，否则 Rgn 会退化成椭圆
    let mut r = ((14.0 * SCALE) as i32).max(6);
    r = r.min(w.min(h) / 2);
    let rgn = CreateRoundRectRgn(0, 0, w + 1, h + 1, r, r);
    if rgn.is_invalid() {
        return;
    }
    // 设置成功后该 region 归系统所有，不要再 DeleteObject
    let _ = SetWindowRgn(hwnd, rgn, true);
}

/// 窗口的圆角半径（逻辑像素按当前缩放换算，且不超过短边一半）
pub(crate) unsafe fn window_radius(w: i32, h: i32) -> f32 {
    let r = (14.0 * SCALE).max(6.0);
    r.min((w.min(h) / 2) as f32)
}

// ---------- per-pixel alpha 提交（圆角抗锯齿）----------
//
// 以前是靠 SetWindowRgn 裁圆角，那个区域是 1 位蒙版：圆角只有「在/不在」两种
// 像素，边缘是一排台阶，放在深色背景上特别扎眼。改成 UpdateLayeredWindow
// 提交一张 32 位带 alpha 的位图，圆角按覆盖率算 alpha，边缘才真正平滑。
pub(crate) static mut LAYER_DC: isize = 0;
pub(crate) static mut LAYER_BMP: isize = 0;
pub(crate) static mut LAYER_BITS: *mut u32 = ptr::null_mut();
pub(crate) static mut LAYER_W: i32 = 0;
pub(crate) static mut LAYER_H: i32 = 0;

/// 取（必要时重建）提交用的分层位图 DC
pub(crate) unsafe fn layer_surface(w: i32, h: i32) -> HDC {
    if LAYER_DC != 0 && LAYER_W == w && LAYER_H == h {
        return HDC(LAYER_DC as *mut core::ffi::c_void);
    }
    if LAYER_DC != 0 {
        DeleteDC(HDC(LAYER_DC as *mut core::ffi::c_void));
        DeleteObject(HGDIOBJ(LAYER_BMP as *mut core::ffi::c_void));
        LAYER_DC = 0;
        LAYER_BMP = 0;
        LAYER_BITS = ptr::null_mut();
        LAYER_W = 0;
        LAYER_H = 0;
    }
    if w <= 0 || h <= 0 {
        return HDC(ptr::null_mut());
    }
    let screen = GetDC(None);
    let bi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h, // 负值 = 自上而下
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        bmiColors: [RGBQUAD::default(); 1],
    };
    let mut bits: *mut core::ffi::c_void = ptr::null_mut();
    let dib = match CreateDIBSection(screen, &bi, DIB_RGB_COLORS, &mut bits, None, 0) {
        Ok(d) => d,
        Err(_) => {
            ReleaseDC(None, screen);
            return HDC(ptr::null_mut());
        }
    };
    let mdc = CreateCompatibleDC(screen);
    SelectObject(mdc, HGDIOBJ(dib.0));
    ReleaseDC(None, screen);
    LAYER_DC = mdc.0 as isize;
    LAYER_BMP = dib.0 as isize;
    LAYER_BITS = bits as *mut u32;
    LAYER_W = w;
    LAYER_H = h;
    mdc
}

/// 把整张位图按「圆角矩形」的覆盖率算 alpha，并按 alpha 预乘 RGB。
///
/// 每像素取 4×4 个采样点算覆盖率，圆角边缘就有 17 档 alpha，
/// 比起 1 位的 Rgn 台阶，肉眼几乎看不出锯齿。
/// 圆角覆盖率表：只跟 (宽, 高, 半径) 有关。
/// 窗口尺寸没变就一直复用，不用每次 WM_PAINT 都重算一遍采样。
pub(crate) static mut MASK_W: i32 = 0;
pub(crate) static mut MASK_H: i32 = 0;
pub(crate) static mut MASK_R: f32 = -1.0;
pub(crate) static mut MASK_ALPHA: Vec<u8> = Vec::new();

pub(crate) unsafe fn ensure_mask_table(w: i32, h: i32, radius: f32) {
    if MASK_W == w
        && MASK_H == h
        && (MASK_R - radius).abs() < 0.01
        && MASK_ALPHA.len() == (w * h) as usize
    {
        return;
    }
    let r = radius.max(0.0);
    let fw = w as f32;
    let fh = h as f32;
    const SUB: i32 = 4;
    let units = (SUB * SUB) as u32;
    let mut table = vec![255u8; (w * h) as usize];
    for y in 0..h {
        for x in 0..w {
            let px0 = if x as f32 >= r
                && (x as f32) <= fw - 1.0 - r
                && y as f32 >= r
                && (y as f32) <= fh - 1.0 - r
            {
                255u32
            } else {
                let mut hit = 0u32;
                for sy in 0..SUB {
                    for sx in 0..SUB {
                        let fx = x as f32 + (sx as f32 + 0.5) / SUB as f32;
                        let fy = y as f32 + (sy as f32 + 0.5) / SUB as f32;
                        let cx = fx.clamp(r, (fw - r).max(r));
                        let cy = fy.clamp(r, (fh - r).max(r));
                        let dx = fx - cx;
                        let dy = fy - cy;
                        if dx * dx + dy * dy <= r * r {
                            hit += 1;
                        }
                    }
                }
                hit * 255 / units
            };
            table[(y * w + x) as usize] = px0 as u8;
        }
    }
    MASK_ALPHA = table;
    MASK_W = w;
    MASK_H = h;
    MASK_R = radius;
}

/// 把整张位图按「圆角矩形」的覆盖率算 alpha，并按 alpha 预乘 RGB。
///
/// 每像素取 4×4 个采样点算覆盖率，圆角边缘就有 17 档 alpha，
/// 比起 1 位的 Rgn 台阶，肉眼几乎看不出锯齿。覆盖率表按尺寸缓存。
pub(crate) unsafe fn round_mask(w: i32, h: i32, radius: f32) {
    if LAYER_BITS.is_null() || w <= 0 || h <= 0 {
        return;
    }
    ensure_mask_table(w, h, radius);
    let table = &MASK_ALPHA;
    let px = std::slice::from_raw_parts_mut(LAYER_BITS, (w * h) as usize);
    for (i, p) in px.iter_mut().enumerate() {
        let px0 = table.get(i).copied().unwrap_or(255) as u32;
        let v = *p;
        if px0 >= 255 {
            *p = 0xFF00_0000 | (v & 0x00FF_FFFF);
        } else if px0 == 0 {
            *p = 0;
        } else {
            let rr = ((v & 0xFF) * px0 / 255) & 0xFF;
            let gg = (((v >> 8) & 0xFF) * px0 / 255) & 0xFF;
            let bb = (((v >> 16) & 0xFF) * px0 / 255) & 0xFF;
            *p = (px0 << 24) | (bb << 16) | (gg << 8) | rr;
        }
    }
}

/// 把当前的 LAYER 位图提交给窗口（整体透明度取 FADE_CUR）
pub(crate) unsafe fn present_layer(hwnd: HWND) {
    if LAYER_DC == 0 {
        return;
    }
    let screen = GetDC(None);
    let mut wr = RECT::default();
    if GetWindowRect(hwnd, &mut wr).is_err() {
        ReleaseDC(None, screen);
        return;
    }
    let pt_dst = POINT {
        x: wr.left,
        y: wr.top,
    };
    let size = SIZE {
        cx: LAYER_W,
        cy: LAYER_H,
    };
    let pt_src = POINT { x: 0, y: 0 };
    let bf = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: FADE_CUR.clamp(0, 255) as u8,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    let _ = UpdateLayeredWindow(
        hwnd,
        screen,
        Some(&pt_dst),
        Some(&size),
        HDC(LAYER_DC as *mut core::ffi::c_void),
        Some(&pt_src),
        COLORREF(0),
        Some(&bf),
        ULW_ALPHA,
    );
    ReleaseDC(None, screen);
}
