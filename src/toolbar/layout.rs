// toolbar::layout —— 从 toolbar.rs 拆出的 layout 部分。
use super::*;

/// Tool 枚举没有 repr(u8)，转一个稳定判别值用于渲染签名
pub(crate) fn tool_id(t: Tool) -> u8 {
    match t {
        Tool::None => 0,
        Tool::Pen => 1,
        Tool::Highlighter => 2,
        Tool::Rectangle => 3,
        Tool::Ellipse => 4,
        Tool::Spotlight => 5,
        Tool::Arrow => 6,
        Tool::Polyline => 7,
        Tool::Wavy => 8,
        Tool::Magnifier => 9,
        Tool::Text => 10,
        Tool::Watermark => 11,
        Tool::Number => 12,
        Tool::Mosaic => 13,
        Tool::Eraser => 14,
        Tool::Select => 15,
    }
}

/// WM_MOUSELEAVE（0x02A3）：windows 0.58 把它藏在未启用的 UI::Controls feature 里，
/// 这里必须自定义；漏了的话 match 模式会退化为变量绑定（匹配一切），
/// 把 WM_NCCREATE 也吞掉返回 0，导致工具条窗口创建失败（句柄无效）。
pub(crate) const WM_MOUSELEAVE: u32 = 0x02A3;
/// 鼠标移到工具条「非按钮区」时收到的是 WM_NCMOUSEMOVE（0x00A0，
/// 因为 WM_NCHITTEST 把空隙判成了标题栏），此时要撤掉悬停高亮。
pub(crate) const WM_NCMOUSEMOVE_: u32 = 0x00A0;

pub(crate) const TOOLS: &[(Tool, &str)] = &[
    (Tool::Pen, "画笔"),
    (Tool::Highlighter, "荧光"),
    (Tool::Rectangle, "矩形"),
    (Tool::Ellipse, "圆"),
    (Tool::Text, "文字"),
    (Tool::Arrow, "箭头"),
    (Tool::Polyline, "折线"),
    (Tool::Wavy, "波浪"),
    (Tool::Magnifier, "放大"),
    (Tool::Spotlight, "聚光"),
    (Tool::Watermark, "水印"),
    (Tool::Number, "序号"),
    (Tool::Mosaic, "马赛克"),
];

pub(crate) const PALETTE: &[Color] = &[
    Color(0xFF_FF4D4F), // 红
    Color(0xFF_FF9F0A), // 橙
    Color(0xFF_FFD60A), // 黄
    Color(0xFF_34C759), // 绿
    Color(0xFF_0A84FF), // 蓝
    Color(0xFF_FFFFFF), // 白
    Color(0xFF_1C1C1E), // 黑
];

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Action {
    Tool(Tool),
    Main,
    ColorIdx(usize),
    /// 线宽预览（只是显示，点它没反应）
    WidthPreview,
    /// 粗细 / 字号滑块，可左右拖动
    Slider,
    /// 竖直分隔线（只用来分组，不响应点击）
    Separator,
    Undo,
    Redo,
    Clear,
    /// 「发现新版本」横幅（只在有新版本时才出现在布局里）
    Update,
}

/// 悬停提示文案：<名称>｜<作用>。分隔线和当前已删掉的按钮不给提示。
pub(crate) fn tip_for_action(a: Action) -> Option<&'static str> {
    Some(match a {
        Action::Tool(t) => match t {
            Tool::Pen => "画笔｜拖动自由手绘，Shift+拖动画直线；右键拖动画虚线，Shift+右键画直虚线",
            Tool::Highlighter => "荧光笔｜半透明划重点，按住拖动才生成",
            Tool::Rectangle => "矩形｜拖动画方框，按住 Shift 画正方形",
            Tool::Ellipse => "圆｜拖动画椭圆，按住 Shift 画正圆",
            Tool::Text => "文字｜点击输入，回车确认，可接着写下一处",
            Tool::Arrow => "箭头｜拖出带箭头的指向线；右键拖动画虚线箭头",
            Tool::Polyline => "折线｜连续点击画多段线，双击或右键结束",
            Tool::Wavy => "波浪线｜拖出波浪下划线，适合圈注",
            Tool::Magnifier => "放大镜｜局部放大，滚轮调范围，Ctrl+滚轮调倍率",
            Tool::Spotlight => "聚光灯｜拖圆改位置，拉边缘调范围",
            Tool::Watermark => "水印｜点一下开 / 关，Ctrl+滚轮调字号",
            Tool::Number => "序号｜依次标 1、2、3…，删除后可回退",
            Tool::Mosaic => "马赛克｜点一下建框，拖边框调范围",
            Tool::Eraser => "橡皮擦｜按住拖动擦掉图元",
            _ => return None,
        },
        Action::Main => "主图标｜收起 / 展开工具条",
        Action::ColorIdx(_) => "颜色｜选画笔、文字、水印的颜色",
        Action::Slider => "线宽 / 字号｜左右拖动调整粗细",
        Action::WidthPreview => "线宽预览｜当前粗细与字号",
        Action::Undo => "撤销｜回退上一步（绘制 / 删除 / 移动 / 缩放 / 改色）",
        Action::Redo => "重做｜把刚撤销的那一步再做回来",
        Action::Clear => "清空｜清掉屏幕上所有图元",
        Action::Update => "新版本｜点击用浏览器打开下载页（提取码 9527）",
        Action::Separator => return None,
    })
}

/// 滑块对应的线宽区间（同时决定字号：font_size = width * 4）
pub(crate) const W_MIN: f32 = 1.0;
pub(crate) const W_MAX: f32 = 40.0;

/// COLORREF 是 0x00BBGGRR，用这个辅助函数按 RGB 顺序写更不容易出错
pub(crate) fn c(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF(((b as u32) << 16) | ((g as u32) << 8) | r as u32)
}

// 官网演示页（screenmarker.9niu.top）工具条 replica 的配色。
// 面板是极浅的竖向渐变，选中/悬停用同一个品牌红 #ff4d4f。
pub(crate) const PANEL_TOP: (u8, u8, u8) = (0xFB, 0xFC, 0xFE);
pub(crate) const PANEL_BOTTOM: (u8, u8, u8) = (0xEE, 0xF1, 0xF6);
pub(crate) const PANEL_LINE: (u8, u8, u8) = (0xE7, 0xEB, 0xF1);
pub(crate) const ACCENT: (u8, u8, u8) = (0xFF, 0x4D, 0x4F);

pub(crate) fn accent() -> COLORREF {
    c(ACCENT.0, ACCENT.1, ACCENT.2)
}

pub(crate) fn lerp_u8(a: u8, b: u8, t: f32) -> u8 {
    ((a as f32 + (b as f32 - a as f32) * t).round()).clamp(0.0, 255.0) as u8
}

pub(crate) fn rect(x: i32, y: i32, w: i32, h: i32) -> RECT {
    RECT {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    }
}

/// 接近纯白的颜色：白底调参区里的预览线 / 滑块填充 / 文字预览会完全看不见，
/// 需要额外衬一层深灰描边才看得出（同时仍能看出「选的是白色」）。
pub(crate) fn is_pale(color: Color) -> bool {
    color.red() >= 235 && color.green() >= 235 && color.blue() >= 235
}

/// 浅色内容在白底上的衬底色
pub(crate) fn ink_shadow() -> COLORREF {
    c(0x8A, 0x90, 0x98)
}

pub(crate) fn hit(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

/// 整体视觉缩放：1.0 = 按 96dpi 原样，0.8 = 整体缩小 20%。
/// 只乘在 SCALE 上，按钮、内边距、色块、图标、圆角、滑块会一起等比缩，
/// 比一个个改 BTN/PAD/... 更不容易漏。
pub(crate) const UI_TUNE: f32 = 0.8;

/// 尺寸基准（96dpi 逻辑像素），layout() 和 paint_content() 共用，
/// 免得改了一处忘了另一处，分隔线/图标就错位
pub(crate) const BTN: f32 = 40.0;   // 方形按钮边长
pub(crate) const PAD: f32 = 6.0;    // 面板内边距
pub(crate) const ROW_GAP: f32 = 4.0; // 两行间距
pub(crate) const GAP: f32 = 3.0;    // 按钮间距
pub(crate) const SW: f32 = 24.0;    // 色块边长
pub(crate) const ICON_INSET: f32 = 6.0; // 图标距按钮边的留白（越大图标越小）

/// 计算布局：返回 (窗口宽, 窗口高, 动作区域列表)
pub(crate) fn layout(s: f32) -> (i32, i32, Vec<(RECT, Action)>) {
    // 工具按钮做成正方形（图标外圈是方的）
    let b = (BTN * s) as i32;
    let b_w = b;
    let b_h = b;
    let pad = (PAD * s) as i32;
    let gap = (GAP * s) as i32;
    let row_gap = (ROW_GAP * s) as i32;
    let sw = (SW * s) as i32;
    let a_w = b;

    let mut items: Vec<(RECT, Action)> = Vec::new();

    // 有了新版本就在最上面挂一条横幅：两行按钮整体下移一格。
    // 没有新版本时 upd_h = 0，布局和原来完全一致，锚点计算不受影响。
    let upd_h = if crate::update::has_update() {
        (28.0 * s) as i32
    } else {
        0
    };
    let top_off = if upd_h > 0 { upd_h + row_gap } else { 0 };
    let y1 = pad + top_off;

    // 上行：工具
    for (i, (t, _)) in TOOLS.iter().enumerate() {
        let x = pad + (i as i32) * (b_w + gap);
        items.push((rect(x, y1, b_w, b_h), Action::Tool(*t)));
    }
    let row1_end = pad + (TOOLS.len() as i32) * b_w + (TOOLS.len() as i32 - 1) * gap;

    // 下行
    let y2 = y1 + b_h + row_gap;
    let mut x = pad;

    // 主图标
    items.push((rect(x, y2, b_w, b_h), Action::Main));
    x += b_w + gap * 2;

    // 颜色色块
    let sw_y = y2 + (b_h - sw) / 2;
    for i in 0..PALETTE.len() {
        items.push((rect(x, sw_y, sw, sw), Action::ColorIdx(i)));
        x += sw + gap;
    }
    x += gap * 2;

    // 撤回 / 重做 / 擦除 / 清空 四个按钮锚定到上排最右侧四个工具按钮（第 10~13 个），
    // 与上排垂直对齐；分隔线紧贴撤回按钮左侧。这样先算出分隔线的位置，
    // 再反推滑块与线宽预览的宽度，让「调参区」右端正好贴满分隔线左边，不留空白。
    let undo_x = pad + ((TOOLS.len() - 4) as i32) * (b_w + gap);
    let sep_x = undo_x - gap * 2;

    // 竖直分隔线：把「调参区」和「操作按钮」分开
    let sep_h = (b_h as f32 * 0.62) as i32;
    items.push((
        rect(sep_x, y2 + (b_h - sep_h) / 2, gap.max(1), sep_h),
        Action::Separator,
    ));

    let mut row2_end = x;

    // 滑块：右端贴到分隔线左侧，保持固定宽度。
    // 下排多了「重做」一列，滑块从 96 收到 76，把省下的宽度让给线宽预览，
    // 免得预览区被挤得太窄。
    let sl_w = (76.0 * s) as i32;
    let slider_x = sep_x - gap - sl_w;
    items.push((rect(slider_x, sw_y, sl_w, sw), Action::Slider));

    // 线宽预览：占据「色块之后 → 滑块左端」的剩余空间，把空白填满
    let preview_x = x;
    let preview_w = (slider_x - gap - x).max(a_w);
    items.push((rect(preview_x, sw_y, preview_w, sw), Action::WidthPreview));

    for (k, act) in [
        Action::Undo,
        Action::Redo,
        Action::Tool(Tool::Eraser),
        Action::Clear,
    ]
    .iter()
    .enumerate()
    {
        // 上排第 10、11、12、13 个按钮的索引是 9、10、11、12
        let col = TOOLS.len() - 4 + k;
        let bx = pad + (col as i32) * (b_w + gap);
        items.push((rect(bx, y2, a_w, b_h), *act));
        row2_end = row2_end.max(bx + a_w);
    }

    let w = row1_end.max(row2_end) + pad;
    let h = pad * 2 + b_h * 2 + row_gap + top_off;

    // 横幅固定在面板顶端：新版本的提示先被看到，两行按钮在它下面
    if upd_h > 0 {
        items.push((rect(pad, pad, w - pad * 2, upd_h), Action::Update));
    }
    (w, h, items)
}

/// layout() 的按缩放比缓存。
///
/// s 实际只有两个值：命中测试/尺寸用 SCALE，绘制用 SCALE*4（超采样）。
/// 但 WM_NCHITTEST、MOUSEMOVE、PAINT 等 7 处都会调 layout()，每次重建
/// 一份约 27 个矩形的 Vec。这里按 s 缓存进程级条目，命中与绘制共用。
/// 条目用 Box::leak 常驻（最多几个槽，随进程退出回收）。
pub(crate) struct LayoutEntry {
    pub(crate) key: u32,
    /// 算这份布局时有没有「新版本横幅」——同一缩放比下横幅出现/消失会改高度
    pub(crate) upd: bool,
    pub(crate) w: i32,
    pub(crate) h: i32,
    pub(crate) items: Vec<(RECT, Action)>,
}
pub(crate) static LAYOUT_CACHE: OnceLock<Mutex<Vec<&'static LayoutEntry>>> = OnceLock::new();

pub(crate) fn layout_cached(s: f32) -> &'static LayoutEntry {
    let key = s.to_bits();
    let mut slots = LAYOUT_CACHE
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let upd = crate::update::has_update();
    if let Some(e) = slots.iter().find(|e| e.key == key && e.upd == upd) {
        return *e;
    }
    let (w, h, items) = layout(s);
    let e: &'static LayoutEntry = Box::leak(Box::new(LayoutEntry { key, upd, w, h, items }));
    slots.push(e);
    e
}

pub(crate) unsafe fn expanded_size() -> (i32, i32) {
    let e = layout_cached(SCALE);
    (e.w, e.h)
}

pub(crate) unsafe fn collapsed_size() -> i32 {
    ((BTN + PAD * 2.0) * SCALE) as i32
}

/// 展开态里主图标（铅笔）的那一格矩形，用来对齐锚点、避免亮相时图标乱跳。
pub(crate) unsafe fn main_icon_rect() -> RECT {
    layout_cached(SCALE)
        .items
        .iter()
        .find(|(_, a)| *a == Action::Main)
        .map(|(r, _)| *r)
        .unwrap_or(rect(0, 0, (BTN * SCALE) as i32, (BTN * SCALE) as i32))
}
