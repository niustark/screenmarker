// 画布窗口：全屏透明覆盖层，负责合成所有图形 + 鼠标绘制交互。
//
// 渲染管线（每次重绘）：
//   1. Frame::clear         —— 全屏填成「alpha=1 的隐形背景」（可接收鼠标）
//   2. 逐个图形用 GDI 画到 DIB（半透明图形先用占位色画）
//   3. Frame::convert_magic —— 占位色换成真色 + 指定 alpha
//   4. Frame::fix_alpha     —— 画过的像素提升为不透明
//   5. Frame::present       —— UpdateLayeredWindow 提交（逐像素 alpha）

#![allow(dead_code)]

use crate::frame::{Frame, BG_PIXEL, BG_RGB, MAGIC};
use crate::render::*;
use crate::shape::*;
use crate::textedit;

use std::cell::RefCell;
use std::ptr;
use std::rc::Rc;
use std::time::Instant;

use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetCapture, GetKeyState, ReleaseCapture, SetCapture, VK_CONTROL, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForSystem, MDT_EFFECTIVE_DPI};
use windows::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};

// ---------- 双层画布：静态底图 + 浮层 ----------
// 底图 = 背景 + 所有已提交图元 + 擦除孔，只在「图元/擦除/换屏」变化时重建；
// 浮层 = 选中框、马赛克抓手、正在画的那一笔预览，每帧只重画这一小块。
static mut BASE_PTR: usize = 0;
static mut BASE_TRANSPARENT: bool = false;
static mut BASE_SHAPES_LEN: usize = usize::MAX;
static mut BASE_ERASE_LEN: usize = usize::MAX;
static mut OVERLAY_BB: Option<(i32, i32, i32, i32)> = None;

pub static mut CANVAS_STATE_PTR: usize = 0;
// 工具条句柄：画布显示时必须插到它「下面」，否则全屏画布会盖住工具条，
/// 导致点了按钮却画在画布上（之前就是这个 bug）
static mut CANVAS_TOOLBAR: usize = 0;
static mut FRAME_PTR: usize = 0;
static mut CANVAS_HWND: usize = 0;
static mut CANVAS_HINSTANCE: usize = 0;

// 绘制中的临时状态
static mut CURRENT_DRAWING: Option<Shape> = None;
static mut CURRENT_POLY: Vec<Point> = Vec::new();
static mut DRAW_START: Option<Point> = None;
/// 画笔 / 荧光笔：按下只是「起笔」，光标离起点超过这个距离才真正生成笔迹。
/// 单击（或按下时手抖一两像素）不会留下一个孤立的小点 / 色斑。
const FREEHAND_MIN_DRAG: f32 = 4.0;
/// 画完图元后是否自动选中（显示手柄框）：
///   false = 画完不选中，想编辑再手动点一下图元（当前试验态）；
///   true  = 画完即选中，旧的「生成即选中」行为。
/// 只影响纯绘制图元（矩形/椭圆/箭头/波浪/手绘/马赛克/折线/序号）。
/// 放大镜/聚光灯/文字的选中是它们交互的前提，不受此开关影响。
/// 试完想恢复：把它改回 true 重新编译即可。
const AUTO_SELECT_AFTER_DRAW: bool = false;
static mut SELECTED: Option<usize> = None;
static mut DRAG_LAST: Option<Point> = None;
// 进程级保留一份 state 的 Rc，方便文字编辑框等模块克隆使用
static mut STATE_RC: Option<Rc<RefCell<AppState>>> = None;
// 「穿透态」：退出当前工具、但保留画面的状态下，画布空白区域不再拦截鼠标，
// 点击直接穿透到下面的程序；画了内容的像素仍拦截（还能点选/拖动图元）。
// 进入任何绘制工具、或画布被重新激活绘图时，穿透关掉。
static mut CLICK_THROUGH: bool = false;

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

static mut SNAP: *const SnapShot = ptr::null();
/// 上一次抓底片的时间（拖动途中限流用）
static mut SNAP_AT: Option<Instant> = None;
/// 防止 capture 内部的 hide/show 递归回到 show_canvas → capture
static mut IN_CAPTURE: bool = false;

/// 供 render.rs 取样
pub fn snapshot() -> Option<&'static SnapShot> {
    unsafe {
        if SNAP.is_null() {
            None
        } else {
            Some(&*SNAP)
        }
    }
}

fn set_snapshot(v: SnapShot) {
    unsafe {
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
        if !SNAP.is_null() {
            drop(Box::from_raw(SNAP as *mut SnapShot));
            SNAP = ptr::null();
        }
        SNAP_AT = None;
    }
}

// ---------- 选择 / 移动 / 缩放 ----------
/// 拖动模式掩码：0 = 没在拖；1/2/4/8 = 左/右/上/下（组合成角点）；0x80 = 整体移动
const EDIT_MOVE: u8 = 0x80;
static mut EDIT_MASK: u8 = 0;
static mut EDIT_IDX: usize = usize::MAX;
/// 按下时的鼠标位置
static mut EDIT_P0: Option<Point> = None;
/// 按下时图元的外接框（缩放的基准）
static mut EDIT_BB0: Option<Rect> = None;
/// 按下时图元的一份副本 —— 每次移动都从它重算，
/// 避免「连续缩放时误差累积」把图形越缩越歪
static mut EDIT_BASE: Option<Shape> = None;
/// 本次拖动是否已经补记过一步撤销历史。
/// 单击选中 / 单击不拖动不该产生历史，所以在 `edit_drag` 第一次真正改了
/// 几何时才补记（用 EDIT_BASE 还原出「按下之前」的样子）。
static mut EDIT_HISTORY_DONE: bool = false;

/// 折线橡皮筋：光标位置，用来画「上一个顶点 → 光标」的预览线
static mut POLY_RUBBER: Option<Point> = None;

/// 放大镜是否处于「按下拖动」中
static mut MAG_DRAG: bool = false;
/// 放大镜是否处于「拖圆周改半径」中
static mut MAG_RESIZE: bool = false;
/// 聚光灯是否处于「按下拖动」中
static mut SPOT_DRAG: bool = false;
/// 聚光灯是否处于「拖圆周改半径」中
static mut SPOT_RESIZE: bool = false;

// ---------- 马赛克框（可拖边框调整大小） ----------
/// 当前「激活」的马赛克图元下标（usize::MAX = 无）。只有它显示虚线框。
static mut ACTIVE_MOSAIC: usize = usize::MAX;
/// 缩放/移动状态：位 1=左 2=右 4=上 8=下 16=整体移动
static mut MZ_MASK: u8 = 0;
static mut MZ_IDX: usize = usize::MAX;
static mut MZ_P0: Option<Point> = None;
static mut MZ_RECT0: Option<Rect> = None;
/// 马赛克框最小尺寸
const MZ_MIN: f32 = 24.0;
/// 马赛克框默认尺寸（宽度按需求翻倍，高度不变）
const MZ_DEFAULT: (f32, f32) = (320.0, 90.0);

/// 聚光灯：单击就给的默认半径（像素）
const SPOT_DEFAULT: f32 = 150.0;
/// 聚光灯半径的上下限
const SPOT_MIN: f32 = 20.0;
const SPOT_MAX: f32 = 4000.0;
/// 每格滚轮缩放的比例（乘性缩放比加减固定值手感更均匀）
const SPOT_ZOOM: f32 = 1.10;

/// 放大镜：默认半径、倍率区间、每格滚轮的乘性倍率
const MAG_DEFAULT: f32 = 120.0;
const MAG_MIN_R: f32 = 30.0;
const MAG_MAX_R: f32 = 600.0;
const MAG_ZOOM_MIN: f32 = 1.2;
const MAG_ZOOM_MAX: f32 = 8.0;
const MAG_ZOOM_STEP: f32 = 1.15;

/// 文字字号由粗细滑块派生：滑块 1~40 → 字号 16~160。
/// 和 create_text / textedit 共用，改一处就全变。
pub fn text_size(width: f32) -> f32 {
    (width * 4.0).clamp(16.0, 160.0)
}

/// 水印字号由粗细滑块派生。
/// 系数取 6.5：默认线宽 4.0 → 26px，正好是原来写死的字号，
/// 不改变观感；同时滑块 1~40 对应 20~260px 的可调区间。
pub fn watermark_size(width: f32) -> f32 {
    (width * 6.5).max(20.0)
}

/// 序号圆圈半径同样由粗细滑块派生：滑块 1~40 → 半径 14~120。
/// 默认线宽 4.0 时是 14px，和工作区里原来写死的 (width*3).max(14) 一致。
pub fn number_radius(width: f32) -> f32 {
    (width * 3.0).clamp(14.0, 120.0)
}

fn st_ptr() -> *const RefCell<AppState> {
    unsafe { CANVAS_STATE_PTR as *const RefCell<AppState> }
}

fn hwnd_of() -> HWND {
    unsafe { HWND(CANVAS_HWND as *mut _) }
}

/// 把「我们不需要」的滚轮消息转交给画布下面的窗口。
///
/// 画布是覆盖全屏的 layered 窗口，光标落在画布上时 Windows 会把 WM_MOUSEWHEEL
/// 先投给我们（WindowFromPoint 命中的就是画布）。窗口过程不处理、
/// DefWindowProcW 也不会往下转，结果下层的浏览器 / 网页一动不动 ——
/// 实测前台窗口收到 0 次滚轮。水印工具下的普通滚轮我们明确不消费，
/// 必须显式转交，浏览器才能正常上下滚动。
unsafe fn forward_wheel(hwnd: HWND, wparam: WPARAM, lparam: LPARAM) {
    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);

    // 沿 Z 序从画布往下找：第一个「可见 + 覆盖光标 + 不属于本程序」的窗口
    let mut cur = GetWindow(hwnd, GW_HWNDNEXT).unwrap_or(HWND(ptr::null_mut()));
    let mut target = HWND(ptr::null_mut());
    for _ in 0..64 {
        if cur.is_invalid() {
            break;
        }
        if IsWindowVisible(cur).as_bool() {
            let mut r = RECT::default();
            if GetWindowRect(cur, &mut r).is_ok()
                && pt.x >= r.left
                && pt.x < r.right
                && pt.y >= r.top
                && pt.y < r.bottom
            {
                let mut buf = [0u16; 128];
                let n = GetClassNameW(cur, &mut buf);
                let cls = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
                if !cls.is_empty()
                    && !cls.starts_with("ScreenMarker")
                    && cls != "Progman"
                    && cls != "WorkerW"
                {
                    target = cur;
                    break;
                }
            }
        }
        cur = GetWindow(cur, GW_HWNDNEXT).unwrap_or(HWND(ptr::null_mut()));
    }
    // 兜底：滚轮传统上发给焦点窗口，前台窗口几乎总是用户想滚的那个
    if target.is_invalid() {
        let fg = GetForegroundWindow();
        if !fg.is_invalid() && fg != hwnd {
            target = fg;
        }
    }
    if !target.is_invalid() {
        let _ = PostMessageW(target, WM_MOUSEWHEEL, wparam, lparam);
        crate::dbg::logf!("滚轮转发给下层窗口 hwnd={:?}", target);
    }
}

unsafe extern "system" fn canvas_wndproc(
    hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM,
) -> LRESULT {
    // 全局低级钩子只负责判定 + 投递，实际动作（重绘 / 窗口重排 / 跨进程查询）
    // 一律在窗口过程里执行，避免钩子回调超时被系统摘掉。
    if msg == crate::hooks::WM_APP_HOOK_ACTION {
        crate::hooks::dispatch(wparam.0, lparam.0);
        return LRESULT(0);
    }
    // 节流合并后的补帧
    if msg == WM_TIMER && wparam.0 == REPAINT_TIMER_ID {
        repaint_timer_tick(hwnd);
        return LRESULT(0);
    }
    // 右 Ctrl「延迟收起」到点
    if msg == WM_TIMER && wparam.0 == COLLAPSE_TIMER_ID {
        collapse_timer_fire(hwnd);
        return LRESULT(0);
    }
    let state_ptr = st_ptr();
    match msg {
        WM_PAINT => {
            // 我们用 UpdateLayeredWindow 直接提交画面，这里只需要把无效区域「消化掉」
            let mut ps = PAINTSTRUCT::default();
            let _ = BeginPaint(hwnd, &mut ps);
            let _ = EndPaint(hwnd, &ps);
            repaint(hwnd);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_MOUSEWHEEL => {
            // 水印工具的「直接滚轮」完全不消费：全局钩子那边连动作都不投递，
            // 但系统仍会把这条消息投给全屏画布，必须显式转交给下层窗口，
            // 否则浏览器 / 网页滚不动。Ctrl+滚轮缩放水印、其它工具的滚轮
            // 都由全局钩子处理，不转发（避免一边调图元一边把页面也滚了）。
            let is_watermark = !state_ptr.is_null()
                && (*state_ptr)
                    .try_borrow()
                    .map(|st| st.tool == Tool::Watermark)
                    .unwrap_or(false);
            let ctrl = (GetKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0;
            if is_watermark && !ctrl {
                forward_wheel(hwnd, wparam, lparam);
            }
            LRESULT(0)
        }
        WM_NCHITTEST => {
            // 水印工具激活且未在编辑文字：整窗强制穿透，鼠标落到下层程序
            // （浏览器、输入框等），水印本身作为装饰层仍可见。编辑器入口是
            // 工具栏的水印按钮（点一下弹框），缩放用 Ctrl+滚轮，都不依赖
            // 画布接收鼠标。try_borrow 失败（正重绘）时退回到下方常规判定。
            let wt = if state_ptr.is_null() {
                Tool::None
            } else {
                (*state_ptr).try_borrow().map(|s| s.tool).unwrap_or(Tool::None)
            };
            if wt == Tool::Watermark && !crate::textedit::is_typing() {
                return LRESULT(HTTRANSPARENT as isize);
            }
            // 穿透态：空白区域（alpha=0 的像素）返回 HTTRANSPARENT，
            // 让鼠标事件落到画布下面的程序；画了内容的像素返回 HTCLIENT，
            // 仍能点选/拖动图元。非穿透态一律 HTCLIENT（正常绘图）。
            if !CLICK_THROUGH {
                return LRESULT(HTCLIENT as isize);
            }
            // lparam 是屏幕坐标（低 16 位 x、高 16 位 y，有符号）。
            // 画布是全屏分层窗口、位于 (0,0)，但为稳妥仍转成窗口坐标。
            let sx = (lparam.0 as i16) as i32;
            let sy = ((lparam.0 >> 16) as i16) as i32;
            let mut pt = POINT { x: sx, y: sy };
            ScreenToClient(hwnd, &mut pt);
            let alpha = if FRAME_PTR == 0 {
                0
            } else {
                (*(FRAME_PTR as *const Frame)).alpha_at(pt.x, pt.y)
            };
            if alpha == 0 {
                // 空心图形（矩形 / 椭圆）只有边框有像素，内部是透明的。
                // 退出标注后的穿透态下，点在内部本来会穿透到下层程序，
                // 右键就永远删不掉它（用户反馈的「右键不能关闭图元」）。
                // 这里补一道：只要落在任一可选图元的命中范围里，就交给画布，
                // 让右键删除 / 左键点选照常工作；真正空白处仍照旧穿透。
                let on_shape = {
                    let sp = st_ptr();
                    if sp.is_null() {
                        false
                    } else {
                        (*sp)
                            .try_borrow()
                            .map(|st| {
                                let p = Point::new(pt.x as f32, pt.y as f32);
                                st.shapes.iter().any(|s| s.selectable() && s.hit(p, 2.0))
                            })
                            .unwrap_or(false)
                    }
                };
                if on_shape {
                    LRESULT(HTCLIENT as isize)
                } else {
                    LRESULT(HTTRANSPARENT as isize)
                }
            } else {
                LRESULT(HTCLIENT as isize)
            }
        }
        WM_SETCURSOR => {
            // 擦除工具下把光标换成自绘的半透明橡皮擦；
            // 其它工具交回系统默认（否则从擦除切走时箭头不会变回来）
            let tool = if state_ptr.is_null() {
                Tool::None
            } else {
                (*state_ptr).borrow().tool
            };
            if tool == Tool::Eraser {
                SetCursor(crate::cursor::eraser());
                return LRESULT(1);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_LBUTTONDOWN => {
            crate::hooks::note_our_window_clicked();
            if state_ptr.is_null() {
                return LRESULT(0);
            }
            // 已经开始在画布上动手了，还没到点的「右 Ctrl 延迟收起」作废
            cancel_collapse_timer();
            let p = point_of(lparam);
            crate::dbg::logf!(
                "canvas 收到按下 p=({:.0},{:.0}) tool={:?}",
                p.x,
                p.y,
                (*state_ptr).borrow().tool
            );
            SetCapture(hwnd);
            let tool = (*state_ptr).borrow().tool;
            match tool {
                Tool::Eraser => {
                    // 只擦像素，不删图元：记一笔擦除路径，重绘时按它把像素抹成透明；
                    // 同时记下当前图元数量，之后新画的图形不会被这笔擦除误伤
                    let (r, after) = {
                        let st = (*state_ptr).borrow();
                        ((st.width * 2.0).max(12.0), st.shapes.len())
                    };
                    {
                        let st = (*state_ptr).borrow();
                        // 这一笔只算一步历史（连续划动合并）；快照里带着擦除记录，
                        // 撤销时整笔擦除会一起回退，图元重新显形。
                        crate::history::push_coalesced(&st, crate::history::K_ERASE);
                    }
                    erase_stroke(r, p, after);
                    request_repaint(hwnd);
                }
                // 收纳态的 tool 是 None（不是 Select），两者都按「选择 / 编辑」处理，
                // 这样收起工具条后仍可点选、拖动已画好的图元。
                Tool::None | Tool::Select => {
                    // 按下：优先抓已选中图元的手柄 → 缩放；框内 → 移动；否则重新选。
                    // 点在空白处 = 「我不画了」：取消选中、退出当前功能、工具条收进主图标、
                    // 焦点还给下面窗口。但画布和已经画好的图案必须继续显示 ——
                    // 之前这里直接调 exit_markup()，展开态会把整层画布 SW_HIDE，
                    // 用户看到的就是「点一下空白，刚才画的图全没了」。
                    let hit = {
                        let mut st = (*state_ptr).borrow_mut();
                        edit_begin(&mut st, p)
                    };
                    if !hit {
                        ReleaseCapture();
                        keep_canvas_exit();
                        return LRESULT(0);
                    }
                }
                Tool::Polyline => {
                    CURRENT_POLY.push(p);
                    POLY_RUBBER = Some(p);
                }
                Tool::Spotlight => {
                    // 聚光灯全屏只要一个圆：已经有就把它挪到点击处，不再生成第二个。
                    // 按在圆周上则是「拉边改半径」，圆心不动。
                    mark();
                    let (idx, resize) = {
                        let mut st = (*state_ptr).borrow_mut();
                        let exist = st
                            .shapes
                            .iter()
                            .rposition(|s| matches!(s, Shape::Spotlight { .. }));
                        match exist {
                            Some(i) => {
                                let mut rs = false;
                                if let Some(Shape::Spotlight { center, radius }) = st.shapes.get(i) {
                                    let d = ((p.x - center.x).powi(2)
                                        + (p.y - center.y).powi(2))
                                    .sqrt();
                                    rs = (d - *radius).abs() <= 12.0;
                                }
                                if !rs {
                                    if let Some(Shape::Spotlight { center, .. }) =
                                        st.shapes.get_mut(i)
                                    {
                                        center.x = p.x;
                                        center.y = p.y;
                                    }
                                }
                                (i, rs)
                            }
                            None => {
                                st.shapes.push(Shape::Spotlight {
                                    center: p,
                                    radius: SPOT_DEFAULT,
                                });
                                (st.shapes.len() - 1, false)
                            }
                        }
                    };
                    SELECTED = Some(idx);
                    SPOT_RESIZE = resize;
                    SPOT_DRAG = !resize;
                }
                Tool::Magnifier => {
                    // 同理：只保留一个圆，按圆周 = 调半径，按别处 = 挪圆心
                    mark();
                    let (idx, resize) = {
                        let mut st = (*state_ptr).borrow_mut();
                        let exist = st
                            .shapes
                            .iter()
                            .rposition(|s| matches!(s, Shape::Magnifier { .. }));
                        match exist {
                            Some(i) => {
                                let mut rs = false;
                                if let Some(Shape::Magnifier { center, radius, .. }) =
                                    st.shapes.get(i)
                                {
                                    let d = ((p.x - center.x).powi(2)
                                        + (p.y - center.y).powi(2))
                                    .sqrt();
                                    rs = (d - *radius).abs() <= 12.0;
                                }
                                if !rs {
                                    if let Some(Shape::Magnifier { center, .. }) =
                                        st.shapes.get_mut(i)
                                    {
                                        center.x = p.x;
                                        center.y = p.y;
                                    }
                                }
                                (i, rs)
                            }
                            None => {
                                st.shapes.push(Shape::Magnifier {
                                    center: p,
                                    radius: MAG_DEFAULT,
                                    zoom: 2.0,
                                });
                                (st.shapes.len() - 1, false)
                            }
                        }
                    };
                    // 立刻选中它：滚轮调倍率、拖动改位置都作用在它身上
                    SELECTED = Some(idx);
                    MAG_RESIZE = resize;
                    MAG_DRAG = !resize;
                    // 圆心 / 半径刚被改过，底片必须按新几何重抓（局部区域，很快）
                    ensure_magnifier_snapshot(true);
                }
                Tool::Text => {
                    // 先看是不是点在已有文字上：命中就进通用编辑（移动 + 手柄缩放），
                    // 不再新建一个空框压在它上面 —— 文字画完也能直接选中拖动
                    let on_text = {
                        let st = (*state_ptr).borrow();
                        st.shapes
                            .iter()
                            .rposition(|s| matches!(s, Shape::Text { .. }) && s.hit(p, 8.0))
                    };
                    if let Some(i) = on_text {
                        SELECTED = Some(i);
                        let mut st = (*state_ptr).borrow_mut();
                        edit_begin(&mut st, p);
                    } else {
                        // 先释放鼠标捕获，避免随后的抬起把刚弹出的输入框打到失焦
                        ReleaseCapture();
                        // 新建文字框算一步（输入框里没写字就关掉的话，提交时会
                        // 把空图元删掉，此时撤销这一下等于没有变化，下文另有处理）
                        mark();
                        // 注意：这里必须先结束 state 的借用，再打开输入框。
                        // 输入框内部还要 borrow_mut，否则 RefCell 双重借用会直接 panic。
                        let info = {
                            let mut st = (*state_ptr).borrow_mut();
                            create_text(&mut st, p)
                        };
                        if let Some((idx, rect)) = info {
                            open_text_editor(idx, rect, "");
                        }
                    }
                }
                Tool::Watermark => {
                    // 水印是整屏平铺文字，没有位置概念：点它 = 改文字内容
                    ReleaseCapture();
                    edit_watermark();
                }
                Tool::Mosaic => {
                    // 已有激活的马赛克：拖边框 = 缩放，拖内部 = 整体移动。
                    // 其它位置单击 = 新建一个 320×90 的框。
                    mark();
                    let mut mask = 0u8;
                    let mut inside = false;
                    let mut r0 = None;
                    {
                        let st = (*state_ptr).borrow();
                        if ACTIVE_MOSAIC != usize::MAX && ACTIVE_MOSAIC < st.shapes.len() {
                            if let Shape::Mosaic { rect, .. } = &st.shapes[ACTIVE_MOSAIC] {
                                mask = mosaic_handle(*rect, p, 10.0);
                                inside = rect.contains(p, 0.0);
                                r0 = Some(*rect);
                            }
                        }
                    }
                    let mut started = false;
                    if let Some(rr) = r0 {
                        if mask != 0 || inside {
                            MZ_IDX = ACTIVE_MOSAIC;
                            MZ_MASK = if mask != 0 { mask } else { 16 };
                            MZ_P0 = Some(p);
                            MZ_RECT0 = Some(rr);
                            started = true;
                        }
                    }
                    if !started {
                        let idx = {
                            let mut st = (*state_ptr).borrow_mut();
                            mosaic_create(&mut st, p)
                        };
                        mosaic_refresh(idx);
                    }
                }
                _ => {
                    // 生成即选中：按在刚画好图元的手柄上 = 缩放、按在它身上 =
                    // 移动，都不再新建图形；按在空白处才画下一个，新图形落定
                    // 后由 end_draw 接管选中，于是可以连续画下去。
                    let editing = {
                        let mut st = (*state_ptr).borrow_mut();
                        edit_selected_only(&mut *st, p)
                    };
                    if !editing {
                        unsafe {
                            SELECTED = None;
                        }
                        let mut st = (*state_ptr).borrow_mut();
                        begin_draw(&mut st, p);
                    }
                }
            }
            raise_toolbar();
            // 自动化验证用：只在 SM_LOG 打开时写，平时不产生任何文件
            if crate::dbg::enabled() {
                let st = (*state_ptr).borrow();
                let mag = st
                    .shapes
                    .iter()
                    .filter(|s| matches!(s, Shape::Magnifier { .. }))
                    .count();
                let spot = st
                    .shapes
                    .iter()
                    .filter(|s| matches!(s, Shape::Spotlight { .. }))
                    .count();
                crate::dbg::logf!(
                    "按下后 放大镜={mag} 聚光灯={spot} 图元总数={}",
                    st.shapes.len()
                );
            }
            repaint(hwnd);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if state_ptr.is_null() {
                return LRESULT(0);
            }
            let p = point_of(lparam);
            let tool = (*state_ptr).borrow().tool;

            // 擦除中每次移动都重设一次：拖得越快，系统越可能来不及派 WM_SETCURSOR
            if tool == Tool::Eraser {
                SetCursor(crate::cursor::eraser());
            }

            // 折线：没按着鼠标时也要跟光标，画出「上一顶点 → 光标」的橡皮筋。
            // 之前两次点击之间画面完全不动，手感就是"点了没反应/很卡"。
            if tool == Tool::Polyline && !CURRENT_POLY.is_empty() {
                let moved = match POLY_RUBBER {
                    Some(q) => (q.x - p.x).abs() + (q.y - p.y).abs() > 1.0,
                    None => true,
                };
                if moved {
                    POLY_RUBBER = Some(p);
                    request_repaint(hwnd);
                }
                return LRESULT(0);
            }

            if GetCapture() != hwnd {
                return LRESULT(0);
            }
            match tool {
                Tool::Eraser => {
                    let (r, after) = {
                        let st = (*state_ptr).borrow();
                        ((st.width * 2.0).max(12.0), st.shapes.len())
                    };
                    erase_stroke(r, p, after);
                    request_repaint(hwnd);
                }
                Tool::None | Tool::Select => {
                    let changed = {
                        let mut st = (*state_ptr).borrow_mut();
                        edit_drag(&mut st, p)
                    };
                    if changed {
                        request_repaint(hwnd);
                    }
                }
                Tool::Magnifier => {
                    // 拖着圆走 / 拉圆边改半径
                    if MAG_DRAG || MAG_RESIZE {
                        let mut changed = false;
                        {
                            let mut st = (*state_ptr).borrow_mut();
                            if let Some(i) = SELECTED {
                                if let Some(Shape::Magnifier { center, radius, .. }) =
                                    st.shapes.get_mut(i)
                                {
                                    if MAG_RESIZE {
                                        let d = ((p.x - center.x).powi(2)
                                            + (p.y - center.y).powi(2))
                                        .sqrt();
                                        *radius = d.clamp(MAG_MIN_R, MAG_MAX_R);
                                    } else {
                                        center.x = p.x;
                                        center.y = p.y;
                                    }
                                    changed = true;
                                }
                            }
                        }
                        if changed {
                            // 底片盖得住就什么都不做（圆心一动，取样框在底片上跟着挪，
                            // 镜内画面天然是实时的）；只有拖出覆盖范围才补抓，
                            // 而且 80ms 限流，避免每帧藏一次画布把拖动拖成幻灯片。
                            ensure_magnifier_snapshot(false);
                            request_repaint(hwnd);
                        }
                    }
                }
                Tool::Spotlight => {
                    // 拖着圆走 / 拉圆边改半径：始终只有这一个圆
                    if SPOT_DRAG || SPOT_RESIZE {
                        let mut changed = false;
                        {
                            let mut st = (*state_ptr).borrow_mut();
                            if let Some(i) = SELECTED {
                                if let Some(Shape::Spotlight { center, radius }) =
                                    st.shapes.get_mut(i)
                                {
                                    if SPOT_RESIZE {
                                        let d = ((p.x - center.x).powi(2)
                                            + (p.y - center.y).powi(2))
                                        .sqrt();
                                        *radius = d.clamp(SPOT_MIN, SPOT_MAX);
                                    } else {
                                        center.x = p.x;
                                        center.y = p.y;
                                    }
                                    changed = true;
                                }
                            }
                        }
                        if changed {
                            request_repaint(hwnd);
                        }
                    }
                }
                Tool::Text => {
                    // 文字工具下点中已有文字 = 普通编辑：整体移动、拖手柄缩放
                    let changed = {
                        let mut st = (*state_ptr).borrow_mut();
                        edit_drag(&mut st, p)
                    };
                    if changed {
                        request_repaint(hwnd);
                    }
                }
                Tool::Mosaic => {
                    if MZ_MASK != 0 && MZ_IDX != usize::MAX {
                        if let (Some(p0), Some(r0)) = (MZ_P0, MZ_RECT0) {
                            let dx = p.x - p0.x;
                            let dy = p.y - p0.y;
                            let mut r = r0;
                            if MZ_MASK & 16 != 0 {
                                r.x = r0.x + dx;
                                r.y = r0.y + dy;
                            } else {
                                if MZ_MASK & 1 != 0 {
                                    let nx = (r0.x + dx).min(r0.right() - MZ_MIN);
                                    r.x = nx;
                                    r.w = r0.right() - nx;
                                }
                                if MZ_MASK & 2 != 0 {
                                    r.w = (r0.w + dx).max(MZ_MIN);
                                }
                                if MZ_MASK & 4 != 0 {
                                    let ny = (r0.y + dy).min(r0.bottom() - MZ_MIN);
                                    r.y = ny;
                                    r.h = r0.bottom() - ny;
                                }
                                if MZ_MASK & 8 != 0 {
                                    r.h = (r0.h + dy).max(MZ_MIN);
                                }
                            }
                            {
                                let mut st = (*state_ptr).borrow_mut();
                                if let Some(Shape::Mosaic { rect, .. }) = st.shapes.get_mut(MZ_IDX) {
                                    *rect = r;
                                }
                            }
                            request_repaint(hwnd);
                        }
                    }
                }
                Tool::Polyline => {}
                _ => {
                    let mut st = (*state_ptr).borrow_mut();
                    if unsafe { EDIT_MASK } != 0 {
                        // 这次拖动是在编辑「刚生成并选中」的图元，不是画新图形
                        edit_drag(&mut *st, p);
                    } else {
                        update_draw(&mut st, p);
                    }
                    drop(st);
                    request_repaint(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            // 拖动期间被合并掉的重绘由下面这次同步 repaint 补上，
            // 先把定时器撤掉，免得紧接着又多提交一帧整屏。
            cancel_pending_repaint(hwnd);
            let p = point_of(lparam);
            let tool = (*state_ptr).borrow().tool;
            // 一笔擦完：不结束的话下一次按下会接着往这条老路径上续
            if tool == Tool::Eraser {
                erase_stroke_end();
            }
            // 折线绘制中（CURRENT_POLY 非空）暂不释放捕获：否则双击的第二拍
            // （UP1 已释放捕获）会落在画布透明像素上，WM_NCHITTEST=HTTRANSPARENT
            // 把 WM_LBUTTONDBLCLK 穿透到下层窗口，双击收尾因此失效。
            // 捕获保留到本折线条 finalize（双击/右键收尾），之后 tool 不再是 Polyline，
            // 下一次 WM_LBUTTONUP 会走到下面的释放分支。
            let poly_drawing = tool == Tool::Polyline && !CURRENT_POLY.is_empty();
            if !poly_drawing {
                // 非绘制态必须先释放捕获，否则后续所有鼠标消息都会被画布截走，
                // 工具条按钮就永远点不动了
                ReleaseCapture();
            }
            if state_ptr.is_null() {
                return LRESULT(0);
            }
            match tool {
                Tool::Mosaic => {
                    // 松手才真正重抓：拖动过程中只是把旧位图拉伸预览
                    if MZ_MASK != 0 {
                        let idx = MZ_IDX;
                        MZ_MASK = 0;
                        MZ_P0 = None;
                        MZ_RECT0 = None;
                        if idx != usize::MAX {
                            mosaic_refresh(idx);
                        }
                    }
                }
                Tool::None | Tool::Select => {
                    // 松手：结束拖动；马赛克被拉过大小要重抓一次，否则糊着
                    let refresh = {
                        let mut st = (*state_ptr).borrow_mut();
                        edit_end(&mut st)
                    };
                    if let Some(i) = refresh {
                        mosaic_refresh(i);
                    }
                }
                Tool::Magnifier => {
                    MAG_DRAG = false;
                    MAG_RESIZE = false;
                    // 松手后按最终位置重抓一块，保证镜内画面是真的
                    ensure_magnifier_snapshot(true);
                }
                Tool::Spotlight => {
                    SPOT_DRAG = false;
                    SPOT_RESIZE = false;
                }
                Tool::Text => {
                    // 文字框拖动/缩放结束
                    let mut st = (*state_ptr).borrow_mut();
                    edit_end(&mut st);
                }
                Tool::Polyline => {
                    POLY_RUBBER = Some(p);
                }
                Tool::Eraser => {}
                _ => {
                    if unsafe { EDIT_MASK } != 0 {
                        // 编辑拖动收尾：edit_end 会告出「马赛克被拉过大小」需要重抓
                        let refresh = {
                            let mut st = (*state_ptr).borrow_mut();
                            edit_end(&mut *st)
                        };
                        if let Some(i) = refresh {
                            mosaic_refresh(i);
                        }
                    } else {
                        let mut st = (*state_ptr).borrow_mut();
                        end_draw(&mut st, p);
                    }
                }
            }
            DRAG_LAST = None;
            // 自动化验证用：松手时把圆形图元的几何打出来
            if crate::dbg::enabled() {
                let st = (*state_ptr).borrow();
                for s in st.shapes.iter() {
                    match s {
                        Shape::Spotlight { center, radius } => crate::dbg::logf!(
                            "几何 聚光 center=({:.0},{:.0}) r={:.0}",
                            center.x, center.y, radius
                        ),
                        Shape::Magnifier {
                            center,
                            radius,
                            zoom,
                        } => crate::dbg::logf!(
                            "几何 放大 center=({:.0},{:.0}) r={:.0} zoom={:.2}",
                            center.x, center.y, radius, zoom
                        ),
                        _ => {}
                    }
                }
            }
            raise_toolbar();
            repaint(hwnd);
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            crate::hooks::note_our_window_clicked();
            if state_ptr.is_null() {
                return LRESULT(0);
            }
            let tool = (*state_ptr).borrow().tool;
            if tool == Tool::Polyline {
                // 双击收尾：双击会先来一个 LBUTTONDOWN 把同一个点又压进去一次，
                // 这里去掉重复点，避免多出一段零长度线段
                if CURRENT_POLY.len() >= 2 {
                    let last = CURRENT_POLY[CURRENT_POLY.len() - 1];
                    let prev = CURRENT_POLY[CURRENT_POLY.len() - 2];
                    if (last.x - prev.x).abs() < 1.0 && (last.y - prev.y).abs() < 1.0 {
                        CURRENT_POLY.pop();
                    }
                }
                let idx = {
                    let mut st = (*state_ptr).borrow_mut();
                    finalize_poly(&mut st);
                    st.shapes.len().checked_sub(1)
                };
                POLY_RUBBER = None;
                // 收尾后是否选中它：按 AUTO_SELECT_AFTER_DRAW 决定（当前试验为不选中）
                SELECTED = if AUTO_SELECT_AFTER_DRAW { idx } else { None };
                {
                    let mut st = (*state_ptr).borrow_mut();
                    st.tool = Tool::Select;
                }
                repaint(hwnd);
            }
            if tool == Tool::Text {
                // 双击已有文字 = 重新编辑内容（文字画完之后还能改）
                let p = point_of(lparam);
                let info = {
                    let st = (*state_ptr).borrow();
                    st.shapes
                        .iter()
                        .rposition(|s| matches!(s, Shape::Text { .. }) && s.hit(p, 8.0))
                        .and_then(|i| match st.shapes.get(i) {
                            Some(Shape::Text { rect, text, .. }) => Some((i, *rect, text.clone())),
                            _ => None,
                        })
                };
                if let Some((i, rect, text)) = info {
                    ReleaseCapture();
                    SELECTED = Some(i);
                    // 改文字内容也算一步：撤销能把改之前的内容退回来
                    mark();
                    open_text_editor(i, rect, &text);
                    repaint(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            crate::hooks::note_our_window_clicked();
            if state_ptr.is_null() {
                return LRESULT(0);
            }
            // 1) 折线正在画：右键 = 收尾，并选中刚画的那条。
            //    注意：折线最后一段是「最后一个顶点 → 光标」的橡皮筋，右键收尾时
            //    若光标位置还没落成顶点（POLY_RUBBER 有值），要把那个点也收进去，
            //    否则用户看到的最后一段会凭空消失。
            if CURRENT_POLY.len() >= 1 {
                if let Some(r) = POLY_RUBBER {
                    let last = CURRENT_POLY.last().copied();
                    let dup = last.map(|l| (l.x - r.x).abs() < 1.0 && (l.y - r.y).abs() < 1.0)
                        .unwrap_or(false);
                    if !dup {
                        CURRENT_POLY.push(r);
                    }
                }
                let idx = {
                    let mut st = (*state_ptr).borrow_mut();
                    finalize_poly(&mut st);
                    st.tool = Tool::Select;
                    st.shapes.len().checked_sub(1)
                };
                POLY_RUBBER = None;
                SELECTED = if AUTO_SELECT_AFTER_DRAW { idx } else { None };
                // 绘制中一直抓着鼠标捕获，收尾后必须释放，否则工具条点不动
                ReleaseCapture();
                repaint(hwnd);
                return LRESULT(0);
            }
            // 2) 右键点在「已经画好的图元」上 = 只删除这一个图元。
            //    必须优先于下面的「右键退出工具」：用户指哪删哪，删完仍停留在
            //    当前工具，接着就能继续画；想退出工具就在空白处右键（不会命中，
            //    自然走回原来的分支）。
            //    两种情况不抢这次右键：
            //      * 折线还在画 —— 上面已收尾并 return；
            //      * 文字 / 水印输入框开着 —— 右键仍要用来「提交并关闭输入框」。
            //    水印是整屏平铺的全局效果（selectable() = false），不会命中，
            //    仍由下面 Tool::Watermark 的专门分支负责删除。
            //    命中范围即 hit_shape() 认定的所有可选中图元：矩形 / 椭圆 / 箭头 /
            //    波浪线 / 自由手绘 / 折线 / 文字 / 序号 / 马赛克 / 聚光灯 / 放大镜。
            if !crate::textedit::is_typing() {
                let p = point_of(lparam);
                let hit = {
                    let st = (*state_ptr).borrow();
                    hit_shape(&st.shapes, p)
                };
                if let Some(i) = hit {
                    // remove_shape 会同步修正 SELECTED / ACTIVE_MOSAIC / MZ_IDX /
                    // EDIT_IDX 以及文字输入框持有的图元下标，不必在这里再补。
                    let (removed, left) = {
                        let mut st = (*state_ptr).borrow_mut();
                        crate::history::push(&st);
                        let ok = remove_shape(&mut *st, i);
                        (ok, st.shapes.len())
                    };
                    if removed {
                        crate::dbg::logf!(
                            "右键删除图元 idx={} 点击=({:.0},{:.0}) 剩余={}",
                            i,
                            p.x,
                            p.y,
                            left
                        );
                        repaint(hwnd);
                        return LRESULT(0);
                    }
                }
            }
            let tool = (*state_ptr).borrow().tool;
            // 文字 / 水印：输入框还开着时，右键 = 提交并关闭输入框。
            // 文字工具提交后**仍留在文字工具**：刚写完的字保持选中（能拖动/缩放），
            // 再点别处就能直接开下一个输入框接着写；以前在这里切到 Select，
            // 用户点下一处会走「空白 = 退出标注」，表现就是工具用完就没了。
            // 水印仍要退出工具，并把整屏水印 shape 一起删掉。
            if tool == Tool::Text || tool == Tool::Watermark {
                if crate::textedit::is_typing() {
                    crate::textedit::commit_open();
                }
                {
                    let mut st = (*state_ptr).borrow_mut();
                    if tool == Tool::Watermark {
                        st.tool = Tool::Select;
                    }
                    CURRENT_DRAWING = None;
                    DRAW_START = None;
                    if tool == Tool::Watermark {
                        while let Some(i) = st
                            .shapes
                            .iter()
                            .rposition(|s| matches!(s, Shape::Watermark { .. }))
                        {
                            remove_shape(&mut *st, i);
                        }
                        crate::dbg::log("右键退出水印 已删除水印");
                    }
                }
                // 文字工具保留提交时选中的那个文字框，不要被重选覆盖
                if tool == Tool::Watermark {
                    SELECTED = last_selectable(state_ptr);
                }
                repaint(hwnd);
                return LRESULT(0);
            }
            match tool {
                // 2) 已经在「选择/编辑」态：只清掉选中框，画布和画好的图案全部留着。
                Tool::None | Tool::Select => {
                    if SELECTED.is_some() {
                        SELECTED = None;
                        repaint(hwnd);
                    } else {
                        keep_canvas_exit();
                    }
                }
                // 3) 聚光灯 / 放大镜：右键退出工具，并把那个圆删掉（不再保留）。
                Tool::Spotlight | Tool::Magnifier => {
                    {
                        let mut st = (*state_ptr).borrow_mut();
                        st.tool = Tool::Select;
                        CURRENT_DRAWING = None;
                        DRAW_START = None;
                        let idx = st.shapes.iter().rposition(|s| match tool {
                            Tool::Spotlight => matches!(s, Shape::Spotlight { .. }),
                            _ => matches!(s, Shape::Magnifier { .. }),
                        });
                        if idx.is_some() {
                            crate::history::push(&st);
                        }
                        let removed = idx.map(|i| remove_shape(&mut *st, i)).unwrap_or(false);
                        crate::dbg::logf!("右键退出{:?} 删除圆={removed}", tool);
                    }
                    select_none();
                    crate::cursor::apply(Tool::Select);
                    repaint(hwnd);
                }
                // 4) 正在用其它工具：退出该工具 → 进入选择/编辑态，
                //    并自动选中刚画好的图元，右键之后立刻就能拖动它。
                _ => {
                    {
                        let mut st = (*state_ptr).borrow_mut();
                        st.tool = Tool::Select;
                        CURRENT_DRAWING = None;
                        DRAW_START = None;
                    }
                    SELECTED = last_selectable(state_ptr);
                    repaint(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn point_of(lparam: LPARAM) -> Point {
    let x = (lparam.0 & 0xFFFF) as i16 as f32;
    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
    Point::new(x, y)
}

/// Shift 是否按着（画矩形/圆时用来锁成正方形/正圆）
fn shift_down() -> bool {
    unsafe { (GetKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0 }
}

// ---------- 重绘 ----------

/// 把单个图形合成到帧缓冲（处理半透明 + 抗锯齿边缘）
fn render_one(f: &Frame, sh: &Shape) {
    match sh {
        Shape::Freehand { color, alpha, .. } if *alpha < 255 => {
            let _ = Renderer::with_override(f.dc(), MAGIC).draw_shape(sh, f.w, f.h);
            let bb = sh.bbox();
            f.convert_magic(
                (bb.x, bb.y, bb.w, bb.h),
                (color.red(), color.green(), color.blue()),
                *alpha,
            );
        }
        Shape::Watermark { color, .. } => {
            // 水印原来给 110 的半透明，铺在白底或深色画面上都发灰看不清，
            // 现在按不透明画（alpha 255）。
            let _ = Renderer::with_override(f.dc(), MAGIC).draw_shape(sh, f.w, f.h);
            f.convert_magic(
                (0.0, 0.0, f.w as f32, f.h as f32),
                (color.red(), color.green(), color.blue()),
                255,
            );
        }
        Shape::Spotlight { center, radius } => {
            Renderer::with_override(f.dc(), MAGIC)
                .spotlight_dim(*center, *radius, f.w, f.h);
            f.convert_magic((0.0, 0.0, f.w as f32, f.h as f32), (0, 0, 0), 150);
            Renderer::new(f.dc()).spotlight_border(*center, *radius);
        }
        _ => {
            // 用 GDI+ 抗锯齿画出来的图形，需要把边缘的混色还原成半透明，
            // 否则那些像素会被 fix_alpha 一律提成不透明，看着就是一圈黑边
            if let Some((bb, c)) = Renderer::new(f.dc()).draw_shape(sh, f.w, f.h) {
                f.unmix(
                    (bb.x, bb.y, bb.w, bb.h),
                    (c.red(), c.green(), c.blue()),
                );
            }
        }
    }
}

// ---------- 重绘节流 ----------
/// 1080p 一帧约 8MB、4K 约 33MB，WM_MOUSEMOVE 每条都整屏提交太贵。
/// 高频路径走 request_repaint()：最多每 16ms 一帧，期间的请求合并成一次
/// 定时器补帧；松手 / 按下 / 滚轮等低频路径仍走同步 repaint()，立刻见效。
const FRAME_MS: u32 = 16;
const REPAINT_TIMER_ID: usize = 0x534D_5250; // "SMRP"
static mut LAST_REPAINT: Option<Instant> = None;
static mut REPAINT_TIMER_ON: bool = false;

// ---------- 右 Ctrl「延迟收起」 ----------
// 展开态按右 Ctrl 原本立刻收起；但「双击清屏」的第一下也是收起，
// 于是清屏会先闪一下（收起→又展开）再清屏。改成按下先起一个定时器：
// 360ms 内来了第二下就取消这次收起、直接清屏（工具条全程不动），
// 超时没人再按才真的收起。收纳 / 穿透态仍是按下立刻展开，那条路径不加延迟。
const COLLAPSE_TIMER_ID: usize = 0x534D_5243; // "SMRC"
static mut COLLAPSE_ARMED: bool = false;

/// 起「延迟收起」定时器（由全局钩子 post 过来，所以一定在窗口过程里执行）
pub fn arm_collapse_timer() {
    unsafe {
        let h = hwnd_of();
        if h.is_invalid() {
            // 没窗口就别把动作丢了，直接收起
            crate::toolbar::toggle_collapse();
            return;
        }
        let _ = KillTimer(h, COLLAPSE_TIMER_ID);
        // 比双击判定窗口稍长，保证「第二下」一定先到
        SetTimer(h, COLLAPSE_TIMER_ID, crate::hooks::RCTRL_DBL_MS + 30, None);
        COLLAPSE_ARMED = true;
    }
}

/// 取消还没到点的收起（双击清屏、点工具条、开始在画布上画时都要调）
pub fn cancel_collapse_timer() {
    unsafe {
        if !COLLAPSE_ARMED {
            return;
        }
        COLLAPSE_ARMED = false;
        let h = hwnd_of();
        if !h.is_invalid() {
            let _ = KillTimer(h, COLLAPSE_TIMER_ID);
        }
    }
}

/// 定时器到点：没有第二下来打岔，这次收起才真的执行
unsafe fn collapse_timer_fire(hwnd: HWND) {
    let _ = KillTimer(hwnd, COLLAPSE_TIMER_ID);
    let armed = COLLAPSE_ARMED;
    COLLAPSE_ARMED = false;
    if armed {
        crate::toolbar::toggle_collapse();
    }
}

pub fn request_repaint(hwnd: HWND) {
    unsafe {
        let now = Instant::now();
        let due = LAST_REPAINT
            .map(|t| now.duration_since(t).as_millis() >= FRAME_MS as u128)
            .unwrap_or(true);
        if due {
            LAST_REPAINT = Some(now);
            repaint(hwnd);
        } else if !REPAINT_TIMER_ON {
            REPAINT_TIMER_ON = SetTimer(hwnd, REPAINT_TIMER_ID, FRAME_MS, None) != 0;
        }
    }
}

pub fn request_repaint_global() {
    let h = hwnd_of();
    if !h.is_invalid() && unsafe { IsWindowVisible(h).as_bool() } {
        request_repaint(h);
    }
}

/// 定时器到点：把合并掉的请求补成最后一帧。
fn repaint_timer_tick(hwnd: HWND) {
    unsafe {
        let _ = KillTimer(hwnd, REPAINT_TIMER_ID);
        REPAINT_TIMER_ON = false;
    }
    repaint(hwnd);
}

/// 松手这类「马上要同步重绘」的时刻：取消待补帧，避免重复提交整屏。
pub fn cancel_pending_repaint(hwnd: HWND) {
    unsafe {
        if REPAINT_TIMER_ON {
            let _ = KillTimer(hwnd, REPAINT_TIMER_ID);
            REPAINT_TIMER_ON = false;
        }
    }
}

/// 是否真的有选中的图元。给全局键盘钩子在回调里做轻量判定：
/// 只查本地状态，绝不在这里重绘；try_borrow 避免与窗口过程的借用撞车后 panic
/// （release 是 panic=abort，一崩就是整个进程）。
pub fn has_selection() -> bool {
    let sp = st_ptr();
    if sp.is_null() {
        return false;
    }
    unsafe {
        let n = match (*sp).try_borrow() {
            Ok(st) => st.shapes.len(),
            Err(_) => 0,
        };
        matches!(SELECTED, Some(i) if i < n)
    }
}

/// 当前着画的显示器矩形（物理像素，虚拟桌面坐标）。
/// 画布只覆盖「光标所在的那一块屏」，不拼成整个虚拟桌面：
///   1. 帧缓冲永远只有一块屏那么大，接几块屏都不会涨内存；
///   2. 各屏缩放比例不同也不会出现坐标错位（一块屏内只有一种 DPI）。
pub static mut SCR_X: i32 = 0;
pub static mut SCR_Y: i32 = 0;
pub static mut SCR_W: i32 = 0;
pub static mut SCR_H: i32 = 0;

/// 画布所在的显示器矩形
pub fn screen_bounds() -> (i32, i32, i32, i32) {
    unsafe {
        if SCR_W <= 0 || SCR_H <= 0 {
            let sw = GetSystemMetrics(SM_CXSCREEN);
            let sh = GetSystemMetrics(SM_CYSCREEN);
            SCR_X = 0;
            SCR_Y = 0;
            SCR_W = sw;
            SCR_H = sh;
            return (0, 0, sw, sh);
        }
        (SCR_X, SCR_Y, SCR_W, SCR_H)
    }
}

/// 客户坐标 → 屏幕坐标的偏移（画布窗口左上角在虚拟桌面里的位置）
pub fn screen_offset() -> (i32, i32) {
    let (x, y, _, _) = screen_bounds();
    (x, y)
}

/// 抓「客户坐标」里的一块屏幕内容。
/// render::capture_screen 要的是屏幕坐标，而图元坐标是相对画布窗口的：
/// 画布窗口不在 (0,0) 时（副屏在主屏左边还会是负数），必须在这里补偏移。
fn capture_client(x: i32, y: i32, w: i32, h: i32) -> Option<(Vec<u8>, i32, i32)> {
    let (ox, oy) = screen_offset();
    capture_screen(x + ox, y + oy, w, h)
}

unsafe fn monitor_rect_at(pt: POINT) -> RECT {
    let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !mon.is_invalid() && GetMonitorInfoW(mon, &mut mi).as_bool() {
        mi.rcMonitor
    } else {
        RECT {
            left: 0,
            top: 0,
            right: GetSystemMetrics(SM_CXSCREEN),
            bottom: GetSystemMetrics(SM_CYSCREEN),
        }
    }
}

/// 光标当前所在显示器的矩形
pub fn cursor_monitor_rect() -> RECT {
    unsafe {
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        monitor_rect_at(pt)
    }
}

/// 画布所在显示器的 effective DPI（96 = 100%）。工具条、字号、光标都按它缩放。
pub fn screen_dpi() -> u32 {
    unsafe {
        let (x, y, w, h) = screen_bounds();
        let pt = POINT {
            x: x + w / 2,
            y: y + h / 2,
        };
        let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut dx = 0u32;
        let mut dy = 0u32;
        if !mon.is_invalid() && GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy).is_ok() {
            dx.max(96)
        } else {
            GetDpiForSystem().max(96)
        }
    }
}

/// 把画布搬到「光标当前所在的那块屏」。
///
/// 返回 true 表示真的换了屏 —— 调用方（工具条展开）要跟着重算缩放、
/// 把工具条也挪过去。
///
/// 换屏等于换了一张画布：不同屏的坐标系互相独立（客户坐标都以各自
/// 左上角为原点），旧图元留着只会变成看不见的幽灵，切回来还会错位，
/// 所以这里连图形和历史一起清掉。
pub fn sync_screen_to_cursor(hwnd: HWND) -> bool {
    unsafe {
        let r = cursor_monitor_rect();
        let w = r.right - r.left;
        let h = r.bottom - r.top;
        if w <= 0 || h <= 0 {
            return false;
        }
        // 只比矩形：帧缓冲在收纳后本来就释放了，拿它当判据会把
        // 「同屏展开」误判成换屏，白清一次图元
        let same = r.left == SCR_X && r.top == SCR_Y && w == SCR_W && h == SCR_H;
        if same {
            return false;
        }
        release_frame();
        drop_snapshot();
        if let Some(rc) = &STATE_RC {
            if let Ok(mut st) = rc.try_borrow_mut() {
                if !st.shapes.is_empty() {
                    crate::dbg::logf!("换屏清空图元 {} 个", st.shapes.len());
                }
                st.shapes.clear();
            }
        }
        crate::history::clear();
        // 换屏等于换画布：擦除记录属于上一块屏的坐标系，跟着一起清
        erase_clear();
        reset_shape_indices();
        reset_transient();
        SCR_X = r.left;
        SCR_Y = r.top;
        SCR_W = w;
        SCR_H = h;
        if !hwnd.is_invalid() {
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                r.left,
                r.top,
                w,
                h,
                SWP_NOACTIVATE,
            );
        }
        crate::dbg::logf!("画布切到显示器 ({},{}) {}x{}", r.left, r.top, w, h);
        true
    }
}

/// 按需创建整屏帧缓冲。画布隐藏时它会被 release_frame() 释放掉，重新显示时
/// 由 repaint()/show_canvas() 走到这里重建（几十毫秒，用户感知不到）。
fn ensure_frame() -> bool {
    unsafe {
        if FRAME_PTR != 0 {
            return true;
        }
        let (_, _, sw, sh) = screen_bounds();
        match Frame::new(sw, sh) {
            Some(f) => {
                FRAME_PTR = Box::into_raw(Box::new(f)) as usize;
                crate::dbg::logf!("帧缓冲按需重建 {sw}x{sh}");
                true
            }
            None => {
                crate::dbg::log("帧缓冲重建失败");
                false
            }
        }
    }
}

/// 释放静态底图（双层画布的第二块整屏 DIB）。
/// 它和帧缓冲一样，只在画布可见时需要，隐藏后就是纯占内存。
fn release_base() {
    unsafe {
        if BASE_PTR == 0 {
            return;
        }
        let p = BASE_PTR as *mut Frame;
        BASE_PTR = 0;
        BASE_SHAPES_LEN = usize::MAX;
        BASE_ERASE_LEN = usize::MAX;
        OVERLAY_BB = None;
        drop(Box::from_raw(p));
    }
}

/// 释放整屏帧缓冲。只在「画布已隐藏、用户退出了标注」时调：
/// 一块 32 位整屏 DIB 是 宽×高×4（3072×1728 ≈ 20MB），画布不可见时
/// 它就是纯占内存。Frame 的 Drop 会把 DIB / DC / 屏幕 DC 都还回去。
pub fn release_frame() {
    unsafe {
        if FRAME_PTR == 0 {
            return;
        }
        let p = FRAME_PTR as *mut Frame;
        FRAME_PTR = 0;
        release_base();
        drop(Box::from_raw(p));
        crate::dbg::log("帧缓冲已释放（画布隐藏）");
    }
}

/// 画面上还有没有放大镜。收纳工具条后要靠它决定底片能不能丢：
/// 放大镜还在图上时，底片就是它显示的内容，丢了镜内会变空。
pub fn has_magnifier() -> bool {
    let sp = st_ptr();
    if sp.is_null() {
        return false;
    }
    match unsafe { (*sp).try_borrow() } {
        Ok(st) => st
            .shapes
            .iter()
            .any(|s| matches!(s, Shape::Magnifier { .. })),
        // 借不到状态就当有，宁可不放
        Err(_) => true,
    }
}

/// 把工作集还给系统：任务管理器里的内存数会立刻掉下来。
/// 只是页换出（私有提交不减），下次用到再缺页换回来，代价很小。
pub fn trim_working_set() {
    unsafe {
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

/// 「已经收进主图标、画布不会再重绘」之后统一在这里还大块内存。
///
/// 必须在**最后一次 repaint 之后**调用 —— repaint() 里的 ensure_frame()
/// 会把帧缓冲重新建出来，提前调等于白放。
///   · 整屏帧缓冲（3072×1728 ≈ 20MB）：展开/重绘时按需重建，几十毫秒
///   · 放大镜底片（≈5MB）：只在图上没有放大镜时才丢，有的话它是镜内显示的内容
///   · 最后页换出，任务管理器上的数字立刻掉一截（和按 Esc 退出的观感一致）
pub fn release_idle_memory() {
    release_frame();
    if !has_magnifier() {
        drop_snapshot();
    }
    trim_working_set();
}

pub fn repaint(hwnd: HWND) {
    unsafe {
        LAST_REPAINT = Some(Instant::now());
        // 帧缓冲是按需重建的（画布隐藏时会被 release_frame 释放）
        if FRAME_PTR == 0 {
            ensure_frame();
        }
        if FRAME_PTR == 0 || hwnd.is_invalid() {
            crate::dbg::log("repaint 跳过：FRAME_PTR=0 或窗口无效");
            return;
        }
        let f = &*(FRAME_PTR as *const Frame);
        let state_ptr = st_ptr();
        // 水印工具下也用真透明背景：下层程序透出来可见，配合 WM_NCHITTEST
        // 的全屏穿透，鼠标可以直接操作下层（浏览器、输入框等），水印文字
        // 作为装饰层叠加。编辑入口是工具栏水印按钮，不依赖画布接收鼠标。
        let watermark_layer = if state_ptr.is_null() {
            false
        } else {
            (*state_ptr)
                .try_borrow()
                .map(|s| s.tool == Tool::Watermark)
                .unwrap_or(false)
        };
        // 穿透态：背景像素 alpha 清成 0（真透明），配合 WS_EX_TRANSPARENT 让
        // 空白区域点击穿透；正常绘图态：背景 alpha=1，接住所有鼠标事件。
        let transparent = CLICK_THROUGH || watermark_layer;
        // 打孔用的背景色：穿透态是 alpha=0 的真透明，正常态是 alpha=1 的可点击背景
        let bg = if transparent { BG_RGB } else { BG_PIXEL };

        // 这一帧是不是「只有浮层在变」：正在画新笔迹 / 拉多边形橡皮筋，
        // 并且没有在拖动已有图元、也没有在擦除（那两种会改底图内容）。
        let previewing = CURRENT_DRAWING.is_some() || !CURRENT_POLY.is_empty();
        let dragging = EDIT_IDX != usize::MAX
            || MZ_IDX != usize::MAX
            || MAG_DRAG
            || MAG_RESIZE
            || SPOT_DRAG
            || SPOT_RESIZE;
        let erasing_now = erasing();
        let (shapes_len, erasures_len) = if state_ptr.is_null() {
            (0usize, 0usize)
        } else {
            match (*state_ptr).try_borrow() {
                Ok(st) => (st.shapes.len(), ERASURES.len()),
                // 借不到（正在被改）：按「必须重建」处理
                Err(_) => (usize::MAX, usize::MAX),
            }
        };

        // 底图能不能直接复用：只有「画新东西」的帧能复用，其余一律重建，
        // 这样图元被移动 / 改色 / 撤销这类改动不会漏到下一帧。
        // 擦除帧是例外：擦除只往底图上打孔，属于「只增不改」，
        // 可以把新加的几个点直接打进底图，不用整屏重放全部擦除记录。
        let base_core_ok =
            BASE_PTR != 0 && BASE_TRANSPARENT == transparent && BASE_SHAPES_LEN == shapes_len;
        let erase_delta = erasures_len.wrapping_sub(BASE_ERASE_LEN);
        let erase_incremental = erasing_now
            && base_core_ok
            && !previewing
            && (erase_delta == 0 || erase_delta == 1);
        let rebuild = dragging
            || (!previewing && !erase_incremental)
            || BASE_PTR == 0
            || !base_core_ok
            || (!erase_incremental && BASE_ERASE_LEN != erasures_len);

        let now_reg = if state_ptr.is_null() {
            None
        } else {
            match (*state_ptr).try_borrow() {
                Ok(st) => overlay_region(&st, f.w, f.h),
                Err(_) => None,
            }
        };
        // 上一帧浮层留下的像素也得擦掉，所以还原区域是「上一帧 ∪ 这一帧」
        let restore = union_bb(OVERLAY_BB, now_reg);

        // 擦除帧：把这一笔新加的点打进底图，只把那一段的矩形拷回显示帧
        let mut punched: Option<(i32, i32, i32, i32)> = None;
        if erase_incremental {
            let b = &*(BASE_PTR as *const Frame);
            let (done, bb) = punch_new_erase_points(b, bg);
            ERASE_PUNCHED = done;
            punched = bb;
        }

        if rebuild {
            build_base(f, transparent, state_ptr, shapes_len, erasures_len);
            if BASE_PTR != 0 {
                let b = &*(BASE_PTR as *const Frame);
                f.copy_all_from(b);
            } else {
                // 底图没建起来（内存不够）：退化成直接清屏，至少不画错
                if transparent {
                    f.clear_transparent();
                } else {
                    f.clear();
                }
            }
        } else if BASE_PTR != 0 {
            let b = &*(BASE_PTR as *const Frame);
            if let Some((x0, y0, x1, y1)) = restore {
                f.copy_region_from(b, x0, y0, x1, y1);
            }
            if let Some((x0, y0, x1, y1)) = punched {
                f.copy_region_from(b, x0, y0, x1, y1);
            }
        }

        draw_overlay(f, state_ptr);

        // 只把浮层 / 新孔那一小块「画过的像素」提成不透明，不再整屏扫
        if let Some((x0, y0, x1, y1)) = union_bb(restore, punched) {
            f.fix_alpha_region(x0, y0, x1, y1);
        }
        OVERLAY_BB = now_reg;

        f.present(hwnd);
    }
    // 画布和工具条都在 TOPMOST 带里，任何一次重排（比如文字框被销毁）
    // 都可能把画布顶到工具条上面，导致工具条按钮点不动。
    // 每次重绘都把工具条提回去：位置尺寸都没变，代价很小。
    raise_toolbar();
}

/// 矩形并集（坐标已裁到画布内）
fn union_bb(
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
fn bb_rect(bb: Rect, pad: f32, cw: i32, ch: i32) -> (i32, i32, i32, i32) {
    let x0 = (bb.x - pad).floor().max(0.0) as i32;
    let y0 = (bb.y - pad).floor().max(0.0) as i32;
    let x1 = (bb.right() + pad).ceil().min(cw as f32) as i32;
    let y1 = (bb.bottom() + pad).ceil().min(ch as f32) as i32;
    (x0, y0, x1.max(x0), y1.max(y0))
}

/// 这一帧要画的浮层覆盖了哪块区域（选中框 / 马赛克抓手 / 实时预览）。
/// 只重画这一块，比整屏重来省一个数量级。
unsafe fn overlay_region(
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
                    Shape::Spotlight { center, radius }
                    | Shape::Magnifier { center, radius, .. } => Rect {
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
unsafe fn build_base(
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
unsafe fn draw_overlay(f: &Frame, state_ptr: *const RefCell<AppState>) {
    if !state_ptr.is_null() {
        if let Ok(st) = (*state_ptr).try_borrow() {
            // 选中框
            if let Some(idx) = SELECTED {
                if idx < st.shapes.len() {
                    let already_dashed = st.tool == Tool::Mosaic && ACTIVE_MOSAIC == idx;
                    if !already_dashed {
                        match &st.shapes[idx] {
                            // 圆形图元只画圆周上的 4 个圆点，不套外接方框
                            Shape::Spotlight { center, radius }
                            | Shape::Magnifier { center, radius, .. } => {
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
        render_one(f, sh);
    }
    if !CURRENT_POLY.is_empty() {
        // 预览把「光标当前位置」也接上去，形成橡皮筋；
        // 颜色/线宽取当前设置，所见即所得。
        // 顶点缓冲复用同一块内存（每帧重排一遍），不再 clone 一条新 Vec。
        let mut buf = std::mem::take(&mut POLY_PREVIEW);
        buf.clear();
        buf.extend_from_slice(&CURRENT_POLY);
        if let Some(r) = POLY_RUBBER {
            buf.push(r);
        } else if buf.len() == 1 {
            buf.push(buf[0]);
        }
        let (c, w) = if state_ptr.is_null() {
            (Color::rgb(255, 77, 79), 4.0)
        } else {
            match (*state_ptr).try_borrow() {
                Ok(st) => (st.color, st.width),
                Err(_) => (Color::rgb(255, 77, 79), 4.0),
            }
        };
        let preview = Shape::Polyline {
            points: buf,
            color: c,
            width: w,
        };
        render_one(f, &preview);
        // 渲染完把缓冲还回去，下一帧继续用同一块容量
        if let Shape::Polyline { points, .. } = preview {
            POLY_PREVIEW = points;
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

/// 滚轮缩放聚光灯半径（由全局滚轮钩子在 Spotlight 工具下调用）。
/// 优先缩放选中的那个，没选中就缩放最后画的那个。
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
            if let Some(Shape::Spotlight { radius, .. }) = st.shapes.get_mut(i) {
                let k = if up { SPOT_ZOOM } else { 1.0 / SPOT_ZOOM };
                *radius = (*radius * k).clamp(SPOT_MIN, SPOT_MAX);
                crate::dbg::logf!("滚轮 聚光半径 r={:.0}", radius);
                changed = true;
            }
        }
    }
    if changed {
        repaint_global();
    }
}

/// 让已铺的水印跟随「当前颜色 + 粗细滑块」。
///
/// 只在水印工具下生效：其它工具改颜色时不应该把之前画好的水印也改掉。
/// 这里不重绘，调用方（工具条）本来就会紧接着重绘一次。
pub fn sync_watermark() {
    let sp = st_ptr();
    if sp.is_null() {
        return;
    }
    let mut st = unsafe { (*sp).borrow_mut() };
    if st.tool != Tool::Watermark {
        return;
    }
    let color = st.color;
    let size = watermark_size(st.width);
    let mut n = 0;
    for sh in st.shapes.iter_mut() {
        if let Shape::Watermark {
            color: c, size: sz, ..
        } = sh
        {
            *c = color;
            *sz = size;
            n += 1;
        }
    }
    // 只在开了 SM_LOG 时写文件，方便自动化验证「颜色/字号确实传到了水印上」
    crate::dbg::logf!(
        "水印同步 个数={n} color=({},{},{}) size={size:.1}",
        color.red(),
        color.green(),
        color.blue()
    );
}

/// 供其它模块调用：重新把工具条提回画布之上。
/// 典型场景：文字框（TOPMOST）被销毁时，Windows 会重排 TOPMOST 带，
/// 画布有可能被顶到工具条上面，必须在这之后再提一次。
pub fn reassert_toolbar() {
    raise_toolbar();
}

/// 把工具条重新提到画布之上。
/// 画布被点一下会被「激活」，激活会在 TOPMOST 组里把画布顶到最前面，
/// 于是工具条被盖住、按钮点不动。除了给画布加 WS_EX_NOACTIVATE，
/// 这里再补一道保险。
fn raise_toolbar() {
    unsafe {
        let tb = HWND(CANVAS_TOOLBAR as *mut _);
        let cv = hwnd_of();
        if tb.is_invalid() || cv.is_invalid() || !IsWindowVisible(cv).as_bool() {
            return;
        }
        // 之前是「把工具条提到 HWND_TOPMOST」，但对已经 topmost 的窗口
        // 这个调用不一定真的重排（画布仍可能压在工具条上）。
        // 改成把画布主动插到工具条后面 —— 相对顺序是确定的。
        SetWindowPos(
            cv,
            tb,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

pub fn repaint_global() {
    let h = hwnd_of();
    if !h.is_invalid() && unsafe { IsWindowVisible(h).as_bool() } {
        repaint(h);
    }
}

/// 由 main 在工具条创建后调用，建立「画布在工具条之下」的 Z 序
pub fn set_toolbar(hwnd: HWND) {
    unsafe {
        CANVAS_TOOLBAR = hwnd.0 as usize;
    }
}

pub fn show_canvas(hwnd: HWND) {
    unsafe {
        ShowWindow(hwnd, SW_SHOW);
        let toolbar = HWND(CANVAS_TOOLBAR as *mut _);
        if !toolbar.is_invalid() {
            // 把画布插到工具条后面（即 Z 序更低），保证工具条始终可点
            SetWindowPos(
                hwnd,
                toolbar,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        } else {
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
            );
        }
    }
    // 画布马上要显示出来：放大镜的底片如果被释放过、或已经盖不住取样范围，
    // 先补抓一块（内部有 IN_CAPTURE 递归保护，抓完会再调回这里）
    ensure_magnifier_snapshot(false);
    repaint(hwnd);
}

pub fn hide_canvas(hwnd: HWND) {
    unsafe {
        ShowWindow(hwnd, SW_HIDE);
    }
}

// ---------- 绘制逻辑 ----------

fn begin_draw(st: &mut AppState, p: Point) {
    unsafe {
        DRAW_START = Some(p);
        CURRENT_DRAWING = match st.tool {
            // 画笔 / 荧光笔按下时只记起笔点（DRAW_START），不建临时图形：
            // 真正的笔迹由 update_draw 在「拖动超过阈值」时才生成。
            // 这样单击不会留下一个孤立小点，也不会有按下瞬间闪一下的点。
            Tool::Pen | Tool::Highlighter => None,
            Tool::Rectangle => Some(Shape::Rect {
                rect: Rect {
                    x: p.x,
                    y: p.y,
                    w: 0.0,
                    h: 0.0,
                },
                color: st.color,
                width: st.width,
            }),
            Tool::Ellipse => Some(Shape::Ellipse {
                rect: Rect {
                    x: p.x,
                    y: p.y,
                    w: 0.0,
                    h: 0.0,
                },
                color: st.color,
                width: st.width,
            }),
            Tool::Arrow => Some(Shape::Arrow {
                p1: p,
                p2: p,
                color: st.color,
                width: st.width,
            }),
            Tool::Wavy => Some(Shape::Wavy {
                p1: p,
                p2: p,
                color: st.color,
                width: st.width,
            }),
            Tool::Spotlight => Some(Shape::Spotlight {
                center: p,
                // 一点下去就是个完整的圆，不用拖；之后滚轮调大小
                radius: SPOT_DEFAULT,
            }),
            Tool::Magnifier => None, // 放大镜在 LBUTTONDOWN 里直接落图形
            Tool::Mosaic => Some(Shape::Mosaic {
                rect: Rect {
                    x: p.x,
                    y: p.y,
                    w: 0.0,
                    h: 0.0,
                },
                pixmap: None,
                pixmap_w: 0,
                pixmap_h: 0,
            }),
            Tool::Number => {
                // 编号由「屏幕上还存在的序号」推导，而不是单调递增的计数器：
                // 点了 1、2、3 后右键删掉 3，下一次点仍然出 3，不会跳到 4。
                // 清屏 / 撤销 / 删除任意序号后都会自动补回缺口之后的那个号。
                let num = st
                    .shapes
                    .iter()
                    .filter_map(|s| match s {
                        Shape::Number { number, .. } => Some(*number),
                        _ => None,
                    })
                    .max()
                    .unwrap_or(0)
                    + 1;
                crate::history::push(st);
                st.number_counter = num;
                crate::dbg::logf!("序号生成 num={num} 现存序号数={}", st.shapes.iter().filter(|s| matches!(s, Shape::Number { .. })).count());
                st.shapes.push(Shape::Number {
                    pos: p,
                    number: num,
                    color: st.color,
                    radius: number_radius(st.width),
                });
                // 序号是「点一下直接落定」，不走 end_draw，选中要在这里补。
                SELECTED = if AUTO_SELECT_AFTER_DRAW {
                    Some(st.shapes.len() - 1)
                } else {
                    None
                };
                None
            }
            Tool::Watermark => {
                crate::history::push(st);
                st.shapes.push(Shape::Watermark {
                    text: st.watermark_text.clone(),
                    color: st.color,
                    size: watermark_size(st.width),
                });
                None
            }
            _ => None,
        };
    }
}

fn update_draw(st: &mut AppState, p: Point) {
    unsafe {
        // 画笔 / 荧光笔的「起笔」阶段：CURRENT_DRAWING 还是空的，
        // 只有光标离起笔点足够远才落下图元；阈值内的抖动一律忽略，
        // 松手时 end_draw 拿不到图形，就等于一次普通点击。
        if CURRENT_DRAWING.is_none() && matches!(st.tool, Tool::Pen | Tool::Highlighter) {
            if let Some(start) = DRAW_START {
                let dx = p.x - start.x;
                let dy = p.y - start.y;
                if dx * dx + dy * dy >= FREEHAND_MIN_DRAG * FREEHAND_MIN_DRAG {
                    let (width, alpha) = if st.tool == Tool::Highlighter {
                        (st.width * 2.5, 110)
                    } else {
                        (st.width, 255)
                    };
                    CURRENT_DRAWING = Some(Shape::Freehand {
                        // 起点一并补上，快速甩第一笔也不会丢掉开头那一截
                        points: vec![start, p],
                        color: st.color,
                        width,
                        alpha,
                    });
                }
            }
            return;
        }
        if let Some(sh) = &mut CURRENT_DRAWING {
            match sh {
                Shape::Freehand { points, .. } => points.push(p),
                Shape::Rect { rect, .. } | Shape::Ellipse { rect, .. } => {
                    if let Some(start) = DRAW_START {
                        // 按住 Shift = 正方形 / 正圆：长短边取同一个长度，
                        // 方向跟着鼠标所在象限走，拖起来仍然顺手
                        *rect = if shift_down() {
                            let dx = p.x - start.x;
                            let dy = p.y - start.y;
                            let s = dx.abs().max(dy.abs());
                            let sx = if dx < 0.0 { -1.0 } else { 1.0 };
                            let sy = if dy < 0.0 { -1.0 } else { 1.0 };
                            Rect::from_points(
                                start,
                                Point::new(start.x + s * sx, start.y + s * sy),
                            )
                        } else {
                            Rect::from_points(start, p)
                        };
                    }
                }
                Shape::Mosaic { rect, .. } => {
                    if let Some(start) = DRAW_START {
                        *rect = Rect::from_points(start, p);
                    }
                }
                Shape::Arrow { p2, .. } | Shape::Wavy { p2, .. } => {
                    *p2 = p;
                }
                Shape::Spotlight { center, radius } => {
                    // 聚光灯一点下去就是 SPOT_DEFAULT 的圆，主要靠滚轮缩放。
                    // 这里保留「拖出去改半径」，但要求拖够距离才生效，
                    // 否则手抖几像素就把圆缩成一个小点，很难用。
                    let dx = p.x - center.x;
                    let dy = p.y - center.y;
                    let d = (dx * dx + dy * dy).sqrt();
                    if d > 30.0 {
                        *radius = d.clamp(SPOT_MIN, SPOT_MAX);
                    }
                }
                Shape::Magnifier { center, radius, .. } => {
                    // 建好后拖出去可以改半径；拖动改变位置在 wndproc 里处理
                    let dx = p.x - center.x;
                    let dy = p.y - center.y;
                    let d = (dx * dx + dy * dy).sqrt();
                    if d > 30.0 {
                        *radius = d.clamp(MAG_MIN_R, MAG_MAX_R);
                    }
                }
                _ => {}
            }
        }
    }
}

fn end_draw(st: &mut AppState, p: Point) {
    unsafe {
        let Some(mut sh) = CURRENT_DRAWING.take() else {
            DRAW_START = None;
            return;
        };
        DRAW_START = None;

        // 太小的图形视为误触，丢弃
        let keep = match &sh {
            Shape::Freehand { points, .. } => points.len() > 1,
            Shape::Rect { rect, .. } | Shape::Ellipse { rect, .. } => {
                rect.w > 3.0 && rect.h > 3.0
            }
            Shape::Mosaic { rect, .. } => rect.w > 6.0 && rect.h > 6.0,
            Shape::Arrow { p1, p2, .. } | Shape::Wavy { p1, p2, .. } => {
                let dx = p2.x - p1.x;
                let dy = p2.y - p1.y;
                (dx * dx + dy * dy).sqrt() > 5.0
            }
            Shape::Spotlight { radius, .. } | Shape::Magnifier { radius, .. } => *radius > 10.0,
            _ => true,
        };
        if !keep {
            return;
        }

        // 需要抓屏的图形：先把画布藏起来，避免把自己截进去
        match sh {
            Shape::Mosaic { rect, .. } => {
                hide_canvas(hwnd_of());
                let cap = capture_client(
                    rect.x as i32,
                    rect.y as i32,
                    rect.w as i32,
                    rect.h as i32,
                );
                show_canvas(hwnd_of());
                if let Some((data, w, h)) = cap {
                    let block = (st.width * 2.0).max(8.0) as i32;
                    let px = pixelate(&data, w, h, block);
                    sh = Shape::Mosaic {
                        rect,
                        pixmap: Some(Rc::new(px)),
                        pixmap_w: w,
                        pixmap_h: h,
                    };
                } else {
                    return;
                }
            }
            Shape::Magnifier { .. } => {
                // 放大镜不再抓局部图：内容是渲染时从整屏快照里实时取的，
                // 拖动圆或调倍率都能立刻反映，不会像以前那样"松手才出图"。
            }
            _ => {}
        }
        let _ = p;
        // 自动化验证用：把刚落定图形的几何写进日志（只在 SM_LOG 打开时）
        if crate::dbg::enabled() {
            match &sh {
                Shape::Rect { rect, .. } | Shape::Ellipse { rect, .. } => crate::dbg::logf!(
                    "几何 方框 {:.0}x{:.0} at ({:.0},{:.0})",
                    rect.w, rect.h, rect.x, rect.y
                ),
                Shape::Number { radius, .. } => {
                    crate::dbg::logf!("几何 序号 r={:.0}", radius)
                }
                _ => {}
            }
        }
        // 太小的误触图形和抓屏失败的马赛克都在上面的分支 return 掉了，
        // 走到这里就是真的要落一个图元 —— 记一步历史（此刻还没进 shapes）。
        crate::history::push(st);
        st.shapes.push(sh);
        // 生成即选中：屏幕上当场出现选中框和 8 个手柄，接着就能拖着移动 /
        // 拉手柄缩放，不必先右键退出工具再点一下图形。
        // 太小的误触图形和抓屏失败的马赛克在上面的分支已经 return，不会走到这里。
        // 受 AUTO_SELECT_AFTER_DRAW 控制：当前试验态为画完不选中。
        SELECTED = if AUTO_SELECT_AFTER_DRAW {
            Some(st.shapes.len() - 1)
        } else {
            None
        };
    }
}

fn finalize_poly(st: &mut AppState) {
    unsafe {
        if CURRENT_POLY.len() >= 2 {
            let points = std::mem::take(&mut CURRENT_POLY);
            // 打上折线标记：之后按撤销会先「只退最后一段」，而不是整条回滚
            crate::history::push_tagged(st, crate::history::TAG_POLY);
            st.shapes.push(Shape::Polyline {
                points,
                color: st.color,
                width: st.width,
            });
        } else {
            CURRENT_POLY.clear();
        }
        DRAW_START = None;
    }
}

// ---------- 选择 / 移动 / 缩放（右键退出工具后进入这个模式） ----------

/// 最上面一个可选中的图元下标（右键退出工具后自动选中它）
fn last_selectable(state_ptr: *const RefCell<AppState>) -> Option<usize> {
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
fn edit_selected_only(st: &mut AppState, p: Point) -> bool {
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
fn edit_begin(st: &mut AppState, p: Point) -> bool {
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

fn begin_edit_drag(st: &mut AppState, idx: usize, mask: u8, p: Point, bb: Rect) {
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
fn edit_drag(st: &mut AppState, p: Point) -> bool {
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
fn edit_end(st: &mut AppState) -> Option<usize> {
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

// ---------- 放大镜 ----------

/// 当前放大镜的取样几何：(圆心, 取样半径 = 半径 / 倍率)
fn magnifier_target() -> Option<(Point, f32)> {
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
unsafe fn patch_with_old(data: &mut [u8], w: i32, h: i32, ox: i32, oy: i32) {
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
fn capture_snapshot_near(center: Point, need: f32, sample: f32) {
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

/// 删除第 i 个图元，并同步修正所有指向 `shapes` 的下标。
///
/// Vec::remove 会让后面的元素整体前移；旧代码只调 select_none() 清 SELECTED，
/// ACTIVE_MOSAIC / MZ_IDX / EDIT_IDX 和输入框的 TE_SHAPE_IDX 都没改，
/// 于是选中框、马赛克抓手、滚轮缩放、文字提交可能串到别的图元上。
pub fn remove_shape(st: &mut AppState, i: usize) -> bool {
    if i >= st.shapes.len() {
        return false;
    }
    st.shapes.remove(i);
    unsafe {
        SELECTED = match SELECTED {
            Some(s) if s == i => None,
            Some(s) if s > i => Some(s - 1),
            other => other,
        };
        fn shift(v: usize, i: usize) -> usize {
            if v == usize::MAX || v < i {
                v
            } else if v == i {
                usize::MAX
            } else {
                v - 1
            }
        }
        ACTIVE_MOSAIC = shift(ACTIVE_MOSAIC, i);
        MZ_IDX = shift(MZ_IDX, i);
        EDIT_IDX = shift(EDIT_IDX, i);
        if MZ_IDX == usize::MAX {
            MZ_MASK = 0;
            MZ_P0 = None;
            MZ_RECT0 = None;
        }
        if EDIT_IDX == usize::MAX {
            EDIT_MASK = 0;
            EDIT_BASE = None;
            DRAG_LAST = None;
        }
    }
    textedit::shift_shape_index(i);
    true
}

/// 清掉所有「内容为空」的文字图元。
///
/// 文字工具点一下会**先**插入一个空的 Shape::Text、随后才弹输入框；正常路径由
/// commit_and_close 在提交时把它删掉（text.trim().is_empty() → remove_shape）。
/// 但只要输入框的关闭没走到 commit —— 点工具条切工具（工具条是 NOACTIVATE，
/// 点它不夺焦点，输入框收不到 WM_KILLFOCUS）、输入框被异常销毁、切工具的时序
/// 错开 —— 这条空图元就留在 shapes 里。它平时什么都不画，可一旦被选中，
/// selection_box 照样画出虚线框和 8 个手柄，屏幕上看着就是「凭空多出一个
/// 空文字框」。空文字图元没有任何意义，切工具 / 收工具条时顺手扫掉。
pub fn drop_empty_text() {
    let sp = st_ptr();
    if sp.is_null() {
        return;
    }
    let mut removed = false;
    {
        let mut st = unsafe { (*sp).borrow_mut() };
        let mut i = st.shapes.len();
        while i > 0 {
            i -= 1;
            let empty = match &st.shapes[i] {
                Shape::Text { text, .. } => text.trim().is_empty(),
                _ => false,
            };
            if empty && remove_shape(&mut *st, i) {
                removed = true;
            }
        }
    }
    if removed {
        repaint_global();
    }
}

/// 画布被整体清空 / 撤销时，所有指向 shapes 的下标一次性归零。
pub fn reset_shape_indices() {
    unsafe {
        SELECTED = None;
        ACTIVE_MOSAIC = usize::MAX;
        MZ_IDX = usize::MAX;
        MZ_MASK = 0;
        MZ_P0 = None;
        MZ_RECT0 = None;
        EDIT_IDX = usize::MAX;
        EDIT_MASK = 0;
        EDIT_BASE = None;
        DRAG_LAST = None;
    }
    textedit::reset_shape_index();
}

/// 取消选中（清空/撤销后调用）
pub fn select_none() {
    unsafe {
        SELECTED = None;
        EDIT_MASK = 0;
        EDIT_IDX = usize::MAX;
        EDIT_BASE = None;
    }
}

/// 删除当前选中的图元（Del 键）。返回是否真的删了。
pub fn delete_selected() -> bool {
    // 折线画到一半时 Del = 退掉刚点的那个顶点（这时工具条被鼠标捕获着，
    // 「撤销」按钮点不动，键盘是唯一能就地退点的入口）
    if unsafe { !CURRENT_POLY.is_empty() } {
        if undo_polyline_segment() {
            return true;
        }
    }
    let sp = st_ptr();
    if sp.is_null() {
        return false;
    }
    let removed = {
        let mut st = unsafe { (*sp).borrow_mut() };
        match unsafe { SELECTED } {
            Some(i) => {
                if i < st.shapes.len() {
                    crate::history::push(&st);
                }
                remove_shape(&mut *st, i)
            }
            _ => false,
        }
    };
    if removed {
        select_none();
        repaint_global();
        crate::dbg::log("Del 删除选中图元");
    }
    removed
}

/// 双击右侧 Ctrl：一键清屏。
///
/// 只清「已画出来的图元」和所有临时状态，不改工具 / 不改工具条展开态 /
/// 不隐藏画布 —— 清完可以立刻接着标注。和工具条上的「清屏」按钮是同一件事，
/// 区别是这里由全局键盘钩子触发，光标在别的程序里也能用。
pub fn clear_all() {
    // 输入框还开着就先关掉：水印按「取消」丢弃未确认内容，普通文字先提交，
    // 否则它持有的旧下标会指向已经清掉的图元。
    crate::textedit::cancel_watermark_open();
    crate::textedit::commit_open();
    let sp = st_ptr();
    if !sp.is_null() {
        let mut st = unsafe { (*sp).borrow_mut() };
        // 清屏也算一步可撤销的操作（清完发现删错了能撤回来）
        crate::history::push(&st);
        st.shapes.clear();
        // 编号由现存序号推导，这里顺手把旧计数器归零，语义保持一致
        st.number_counter = 0;
    }
    reset_shape_indices();
    reset_transient();
    // 图元全清了，擦除记录也一起清（撤销时由快照把它带回来）
    erase_clear();
    // 图元全清了，放大镜底片也没用了
    drop_snapshot();
    repaint_global();
    crate::dbg::log("双击右Ctrl 快速清屏");
}

// ---------- 撤销 / 重做 ----------

/// 记一步「操作前」快照。放在真正改图元之前调用。
pub fn mark() {
    let sp = st_ptr();
    if sp.is_null() {
        return;
    }
    if let Ok(st) = unsafe { (*sp).try_borrow() } {
        crate::history::push(&st);
    }
}

/// 连续微调合并成一步（滚轮缩放、拖滑块、橡皮擦划过）
pub fn mark_coalesced(key: u8) {
    let sp = st_ptr();
    if sp.is_null() {
        return;
    }
    if let Ok(st) = unsafe { (*sp).try_borrow() } {
        crate::history::push_coalesced(&st, key);
    }
}

/// 改颜色 / 改线宽前调用。只有真的会改到已画图元（序号、水印的字号/颜色
/// 跟着滑块走）时才记一步 —— 单纯换个颜色本来就只影响「下一笔」，
/// 记进历史只会让撤销多出一次「按了没反应」的空步。
pub fn mark_style() {
    let sp = st_ptr();
    if sp.is_null() {
        return;
    }
    if let Ok(st) = unsafe { (*sp).try_borrow() } {
        let affected = st
            .shapes
            .iter()
            .any(|s| matches!(s, Shape::Number { .. } | Shape::Watermark { .. }));
        if affected {
            crate::history::push_coalesced(&st, crate::history::K_STYLE);
        }
    }
}

/// 历史恢复后统一收尾：清掉所有指向 shapes 的临时下标、按需重建放大镜底片、重绘。
fn after_history_jump() {
    reset_shape_indices();
    reset_transient();
    if has_magnifier() {
        // 底片还在就接着用：为一次撤销重新「藏画布 → 抓屏」会闪一下，
        // 只有恢复出来的放大镜完全没有底片时才补抓。
        if unsafe { SNAP.is_null() } {
            ensure_magnifier_snapshot(true);
        }
    } else {
        drop_snapshot();
    }
    repaint_global();
    crate::toolbar::refresh();
}

/// 撤销一步。返回是否真的撤了（没历史时什么都不做）。
pub fn undo_last() -> bool {
    // 折线优先：撤销 = 退掉最后一个顶点（最后一段），而不是把整条删掉
    if undo_polyline_segment() {
        return true;
    }
    let sp = st_ptr();
    if sp.is_null() {
        return false;
    }
    let ok = {
        let mut st = unsafe { (*sp).borrow_mut() };
        crate::history::undo(&mut st)
    };
    if ok {
        after_history_jump();
        crate::dbg::log("撤销 一步");
    }
    ok
}

/// 「只退折线最后一段」。处理两种情况，返回 true 表示这次撤销已经被折线用掉了：
///
/// 1. **还在画**（`CURRENT_POLY` 里有顶点、尚未落定）——直接砍掉最后一个顶点，
///    退到只剩 1 个点时这次折线作废（等于取消绘制）。期间没进过 shapes，
///    所以不碰历史栈。
/// 2. **已经落定**——只有「最后一个图元是折线」且「撤销栈顶就是它落定那一步」
///    时才逐段退：先砍一个顶点，状态原样留着重做栈，撤销栈保持不动，
///    于是可以连着按、一段一段往回退。
///    退到只剩一段（2 个顶点）时再撤就是整条删除，此时把栈顶那步也丢掉 ——
///    屏幕已经等于「画这条折线之前」，那步再留着只会让下一次撤销空按一次。
fn undo_polyline_segment() -> bool {
    let sp = st_ptr();
    if sp.is_null() {
        return false;
    }
    let h = hwnd_of();

    // 1) 画到一半：退一个顶点
    unsafe {
        if CURRENT_POLY.len() >= 2 {
            CURRENT_POLY.pop();
            POLY_RUBBER = CURRENT_POLY.last().copied();
            if !h.is_invalid() {
                request_repaint(h);
            }
            crate::dbg::logf!("折线 撤销一段，剩余顶点={}", CURRENT_POLY.len());
            return true;
        }
    }
    if crate::history::top_tag() != Some(crate::history::TAG_POLY) {
        return false;
    }

    // 2) 已经落定
    let mut st = unsafe { (*sp).borrow_mut() };
    let n = st.shapes.len();
    let Some(i) = st.shapes.iter().rposition(|s| matches!(s, Shape::Polyline { .. })) else {
        return false;
    };
    // 只退「最新那一条」：它必须是最后一个图元，否则说明后面已经画了别的东西，
    // 这步撤销该按正常顺序回退那些东西
    if i + 1 != n {
        return false;
    }
    let len = match &st.shapes[i] {
        Shape::Polyline { points, .. } => points.len(),
        _ => return false,
    };

    // 改之前先把完整状态存进重做栈，重做能一段一段加回来
    crate::history::push_redo_state(&st, crate::history::TAG_POLY);

    if len <= 2 {
        // 只剩一段，再撤就是整条消失
        remove_shape(&mut st, i);
        crate::history::pop_undo_top();
        crate::dbg::log("折线 撤销到底，整条移除");
    } else if let Some(Shape::Polyline { points, .. }) = st.shapes.get_mut(i) {
        points.pop();
        crate::dbg::logf!("折线 撤销一段，剩余顶点={}", points.len());
    }
    drop(st);

    reset_shape_indices();
    reset_transient();
    if !h.is_invalid() {
        repaint(h);
    }
    crate::toolbar::refresh();
    true
}

/// 重做一步。
pub fn redo_last() -> bool {
    let sp = st_ptr();
    if sp.is_null() {
        return false;
    }
    let ok = {
        let mut st = unsafe { (*sp).borrow_mut() };
        crate::history::redo(&mut st)
    };
    if ok {
        after_history_jump();
        crate::dbg::log("重做 一步");
    }
    ok
}

/// 「软退出」：退出当前功能、工具条收进主图标、焦点还给下面窗口，
/// 但**画布和已经画好的图案必须继续显示**。
///
/// 用在「右键退出工具后，左键点了空白处」以及「选择态下再点右键」。
/// 以前这些地方直接调 exit_markup()，它在工具条展开时会 SW_HIDE 整层画布，
/// 图形虽然还在 state 里，屏幕上却全没了 —— 用户看到的就是「图案消失了」。
/// 现在统一走这里：只收工具条、切回空工具态（None，画布里与 Select 一样
/// 支持点选/拖动），画面原样留在屏幕上，鼠标随后还能点选/拖动任意已画好的图元。
/// 用 None 而不是 Select：全局滚轮钩子靠 tool != None 判断「工具是否激活」，
/// 收纳态留着 Select 会让每格滚轮都偷偷调线宽并重绘整屏。
///
/// 同时进入「穿透态」：空白区域点击穿透到下面的程序，画了内容的像素仍拦截。
pub fn keep_canvas_exit() {
    let sp = st_ptr();
    if !sp.is_null() {
        let mut st = unsafe { (*sp).borrow_mut() };
        st.tool = Tool::None;
    }
    reset_transient();
    select_none();
    // 「不画了但还要看画面」也要把没写字的空文字图元清掉
    drop_empty_text();
    // 进入穿透态：空白区域点击直接穿透到下面的程序，
    // 画了内容的像素仍拦截鼠标（可点选/拖动图元）。
    unsafe {
        CLICK_THROUGH = true;
    }

    let h = hwnd_of();
    // 画布保持可见：这是「图案还保留显示」的关键，绝不 hide_canvas。
    // 若之前被某个手势藏过，这里也把它重新亮出来。
    if !h.is_invalid() && !unsafe { IsWindowVisible(h).as_bool() } {
        show_canvas(h);
    }

    crate::cursor::apply(Tool::Select);
    // 展开态：collapse_to_icon() 内部已经顺带 release_focus()，不要重复调
    // （release_focus 会临时 hide/show 画布，重复一次会明显闪一下）。
    // 已经是收纳态时它什么也不做，这里补一次焦点释放。
    let was_expanded = crate::toolbar::is_expanded();
    crate::toolbar::collapse_to_icon();
    if !was_expanded {
        release_focus();
    }
    // collapse_to_icon → toggle_expanded 的「收起」分支会调 release_focus()：
    // 它先 hide 画布、把前台交还下层程序，再 show 回来。这一 hide/show 会让
    // 画布的 Z 序掉到浏览器等非 TOPMOST 窗口后面 —— 现象就是图案明明还显示着，
    // 点它 / 右键它却全都没反应（WindowFromPoint 直接命中下面的程序）。
    // 收完工具条后把画布重新顶回 TOPMOST 带，保证它仍盖在下层之上。
    if !h.is_invalid() {
        unsafe {
            SetWindowPos(
                h,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
    }
    repaint_global();
    // 收进主图标 + 把画面顶回 TOPMOST 之后，画布不会再重绘了：还内存
    // （必须放在 repaint_global 之后，否则那一次 repaint 又把 20MB 建回来）
    release_idle_memory();
}

/// 工具条切到「选择/绘制工具」时调用：退出穿透态，让画布重新接收鼠标。
/// on=true 恢复穿透，on=false 关闭穿透（重新开始标注）。
pub fn set_click_through(on: bool) {
    unsafe {
        if CLICK_THROUGH != on {
            CLICK_THROUGH = on;
            repaint_global();
        }
    }
}

/// 当前是否处于穿透态（退出工具、保留画面、空白区域点击穿透）。
/// 全局空格快捷键据此让路：穿透态下用户已经回到正常使用电脑，
/// 空格不该再触发工具条。
pub fn is_click_through() -> bool {
    unsafe { CLICK_THROUGH }
}

/// 退出当前功能。
///
/// 两种情形：
///   * 工具条是展开的 —— 整体退出标注：清工具 → 隐藏画布 → 工具条收进主图标 → 焦点还给下面的窗口。
///   * 工具条已经收纳 —— 只退出「当前工具」，画布和已经画好的内容全部留着，
///     工具切到「选择」，鼠标可以直接点选/拖动屏幕上的其它图元。
///
/// 图形本身永远保留在 state 里，下次选工具会原样显示；这不是"清空"。
/// 注意：Esc / 整体退出走这里；左键点空白等「不画了但还要看画面」的手势
/// 走 keep_canvas_exit()。
pub fn exit_markup() {
    let sp = st_ptr();
    let collapsed = !crate::toolbar::is_expanded();
    if collapsed {
        // 收纳态：保留画面，工具切成 None（画布里 None 与 Select 一样可点选/拖动，
        // 但不会让全局滚轮钩子误以为「还有工具在激活」）。
        if !sp.is_null() {
            let mut st = unsafe { (*sp).borrow_mut() };
            st.tool = Tool::None;
        }
        reset_transient();
        select_none();
        // 收纳态退出也进入穿透态：空白区域穿透，画面保留
        unsafe {
            CLICK_THROUGH = true;
        }
        drop_empty_text();
        repaint_global();
        // 收纳态退出：画面还留在屏幕上，但画布不会再重绘了，大块内存同样还回去
        release_idle_memory();
        return;
    }
    if !sp.is_null() {
        let mut st = unsafe { (*sp).borrow_mut() };
        st.tool = Tool::None;
    }
    reset_transient();
    let h = hwnd_of();
    if !h.is_invalid() {
        hide_canvas(h);
    }
    // 整体退出标注后，空格快捷键也休眠：用户已经回到正常使用，
    // 去别的程序打字时空格不该再触发工具条。重新点主图标展开工具条
    // 选工具时会自动关掉穿透态、恢复空格。
    unsafe {
        CLICK_THROUGH = true;
    }
    // 焦点还给光标底下的窗口。落点如果还是我们自己的窗口（工具条/画布）就别抢。
    unsafe {
        let mut pt = POINT::default();
        GetCursorPos(&mut pt);
        let under = WindowFromPoint(pt);
        let tb = HWND(CANVAS_TOOLBAR as *mut _);
        if !under.is_invalid() && under != h && under != tb {
            let _ = SetForegroundWindow(under);
        }
    }
    // 工具条收缩成主图标（顺便把光标换回箭头）
    crate::cursor::apply(Tool::None);
    crate::toolbar::collapse_to_icon();
    // 退出标注时把没写字的空文字图元一并清掉（见 drop_empty_text 的说明）
    drop_empty_text();
    repaint_global();
    // 画布已经隐藏（整体退出标注），整屏 20MB 的帧缓冲这会儿纯属白占：
    // 释放掉，下次展开工具条选工具时由 ensure_frame() 重建。
    release_frame();
    // 放大镜底片同理：画布都藏起来了，底片也一并放掉（重新显示时会补抓）
    drop_snapshot();
    // 页换出，让任务管理器里的数字立刻回落
    trim_working_set();
}

/// 清掉「画到一半」的各种临时状态（不动已落定的图元）
fn reset_transient() {
    unsafe {
        CURRENT_DRAWING = None;
        CURRENT_POLY.clear();
        POLY_RUBBER = None;
        DRAW_START = None;
        DRAG_LAST = None;
        EDIT_MASK = 0;
        EDIT_BASE = None;
        EDIT_IDX = usize::MAX;
        MAG_DRAG = false;
        MAG_RESIZE = false;
        SPOT_DRAG = false;
        SPOT_RESIZE = false;
    }
}

/// 把键盘焦点还给「光标下面那个真正属于别人的窗口」。
///
/// 工具条/画布都是 WS_EX_NOACTIVATE，正常情况下不会抢前台；但文字输入框
/// 是普通窗口，它关掉之后前台有可能还留在我方。空格收纳工具条时调一次，
/// 保证接下来的输入落到用户正在用的程序里（而不是被我们的窗口吃掉）。
pub fn release_focus() {
    unsafe {
        let h = hwnd_of();
        let fg = GetForegroundWindow();
        if fg.is_invalid() {
            return;
        }
        let mut fg_pid = 0u32;
        GetWindowThreadProcessId(fg, Some(&mut fg_pid));
        let mut my_pid = 0u32;
        if !h.is_invalid() {
            GetWindowThreadProcessId(h, Some(&mut my_pid));
        }
        if my_pid == 0 || fg_pid != my_pid {
            return; // 前台本来就不是我们，别乱动
        }
        // 画布铺满全屏，WindowFromPoint 只会返回它自己：
        // 先收起画布问一次，问完立刻恢复（分层窗口的隐藏/显示都很快）
        let vis = IsWindowVisible(h).as_bool();
        if vis {
            ShowWindow(h, SW_HIDE);
        }
        let mut pt = POINT::default();
        GetCursorPos(&mut pt);
        let under = WindowFromPoint(pt);
        let tb = HWND(CANVAS_TOOLBAR as *mut _);
        if !under.is_invalid() && under != h && under != tb {
            let _ = SetForegroundWindow(under);
        }
        if vis {
            show_canvas(h);
        }
    }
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

/// 当前选中的圆形图元类型：0 = 没有，1 = 放大镜，2 = 聚光灯。
/// 滚轮要靠它决定「调范围还是调倍率」。
pub fn selected_circle() -> u8 {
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
            _ => 0,
        }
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
fn mark_wheel_if<F: Fn(&Shape) -> bool>(pred: F) -> bool {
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

fn erase_at(st: &mut AppState, p: Point) {
    let r = (st.width * 2.0).max(12.0);
    // 一次按下 / 一路划过去都只算一步：先看这一下有没有擦到东西，
    // 擦到了才记历史，空点不产生「按了没反应」的撤销步。
    if !st.shapes.iter().any(|s| s.erasable() && s.hit(p, r)) {
        return;
    }
    crate::history::push_coalesced(st, crate::history::K_ERASE);
    let mut i = 0;
    while i < st.shapes.len() {
        if st.shapes[i].erasable() && st.shapes[i].hit(p, r) {
            remove_shape(st, i);
        } else {
            i += 1;
        }
    }
}

// ---------- 橡皮擦：只擦像素，不删图元 ----------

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

static mut ERASURES: Vec<EraseStroke> = Vec::new();
/// 正在拖的这一笔的下标（usize::MAX = 没在擦）
static mut ERASE_CUR: usize = usize::MAX;
/// 当前这一笔里「已经打进底图」的点数。擦除是只增不改的操作，
/// 所以新点可以直接打进底图，不必每帧把所有擦除记录重放一遍。
static mut ERASE_PUNCHED: usize = 0;
/// 折线橡皮筋预览用的顶点缓冲：每帧复用同一块内存，不再 clone 一遍
static mut POLY_PREVIEW: Vec<Point> = Vec::new();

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

fn erase_stroke(r: f32, p: Point, after: usize) {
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

fn erase_stroke_end() {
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
unsafe fn punch_due_erasures(f: &Frame, bg: u32, mut ei: usize, drawn: usize) -> usize {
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
unsafe fn apply_erase_one(f: &Frame, bg: u32, s: &EraseStroke) {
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
unsafe fn punch_new_erase_points(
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
fn punch(px: &mut [u32], w: usize, h: usize, cx: f32, cy: f32, r2: f32, bg: u32) {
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


fn hit_shape(shapes: &[Shape], p: Point) -> Option<usize> {
    for i in (0..shapes.len()).rev() {
        if shapes[i].selectable() && shapes[i].hit(p, 6.0) {
            return Some(i);
        }
    }
    None
}

/// 新建文字框（默认宽 = 10 个字），返回 (索引, 位置) 供随后打开输入框
fn create_text(st: &mut AppState, p: Point) -> Option<(usize, Rect)> {
    {
        let font_size = text_size(st.width);
        let (w, h) = measure_text_box("", font_size as i32, textedit::MIN_CHARS);
        // 别让框跑出屏幕（用当前那块屏的宽高，不是主屏）
        let (sw, sh) = {
            let (_, _, mw, mh) = screen_bounds();
            (mw as f32, mh as f32)
        };
        let x = p.x.min((sw - w).max(0.0)).max(0.0);
        let y = p.y.min((sh - h).max(0.0)).max(0.0);
        let rect = Rect { x, y, w, h };
        st.shapes.push(Shape::Text {
            rect,
            text: String::new(),
            color: st.color,
            font_size,
        });
        let idx = st.shapes.len() - 1;
        Some((idx, rect))
    }
}

// ---------- 马赛克框 ----------

/// 判断点落在矩形哪几条边上（0 = 不在边框上）
fn mosaic_handle(r: Rect, p: Point, tol: f32) -> u8 {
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
fn mosaic_create(st: &mut AppState, p: Point) -> usize {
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
fn mosaic_refresh(idx: usize) {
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

/// 打开文字输入框（此时不能再持有 state 的借用）
fn open_text_editor(idx: usize, rect: Rect, initial: &str) {
    unsafe {
        let hinstance = HINSTANCE(CANVAS_HINSTANCE as *mut _);
        let state_rc = match (&*(std::ptr::addr_of!(STATE_RC))).as_ref() {
            Some(rc) => rc.clone(),
            None => return,
        };
        textedit::open(hinstance, rect, initial, idx, state_rc);
    }
}

/// 令第 idx 个图元处于选中态（文字提交后直接可拖动/缩放）
pub fn select_index(idx: usize) {
    let sp = st_ptr();
    if sp.is_null() {
        return;
    }
    let n = unsafe { (*sp).borrow().shapes.len() };
    unsafe {
        SELECTED = if idx < n { Some(idx) } else { None };
    }
}

/// 按当前 watermark_text / 颜色 / 字号，生成或更新「那一个」水印。
///
/// 水印是整屏平铺的，重复添加只会让画面越来越浓，所以始终只保留一份。
pub fn apply_watermark() {
    let sp = st_ptr();
    if sp.is_null() {
        return;
    }
    {
        let mut st = unsafe { (*sp).borrow_mut() };
        let text = st.watermark_text.trim().to_string();
        let color = st.color;
        let size = watermark_size(st.width);
        let exist = st
            .shapes
            .iter()
            .rposition(|s| matches!(s, Shape::Watermark { .. }));
        // 文字清空 = 移除水印（顺手保留的备用路径：输入框里删光文字回车）。
        // 主要退出通道是「再点一次水印按钮 / 按 Esc」，见 close_watermark()。
        if text.is_empty() {
            if let Some(i) = exist {
                remove_shape(&mut *st, i);
            }
            crate::dbg::log("水印文字为空，移除水印");
            drop(st);
            repaint_global();
            return;
        }
        match exist {
            Some(i) => {
                if let Shape::Watermark {
                    text: t,
                    color: c,
                    size: s,
                } = &mut st.shapes[i]
                {
                    *t = text;
                    *c = color;
                    *s = size;
                }
            }
            None => st.shapes.push(Shape::Watermark { text, color, size }),
        }
        crate::dbg::logf!("水印应用 text={:?}", st.watermark_text);
    }
    repaint_global();
}

/// 弹出水印文字输入框（水印内容可自定义）。
///
/// 水印是整屏平铺的全局效果，一个屏幕上只需要一份，所以这里统一把关：
///   * 屏幕上已经有水印 → 不再弹输入框。点工具/点画布只是回到水印工具，
///     颜色和字号仍可通过工具条同步到已有水印（sync_watermark）；
///   * 想换文字 → 右键删掉水印，再点一次水印工具就会重新问；
///   * 输入框已经开着 → 也不重复弹，避免叠出第二个框。
pub fn edit_watermark() {
    unsafe {
        // 已有水印也不再跳过：再点水印按钮就重新弹框（预填当前文字），
        // 回车后 apply_watermark 直接更新那一份。之前「有了就静默跳过」，
        // 用户会以为水印弹不出来。除非输入框已经开着，那就不重复弹。
        if textedit::is_typing() {
            crate::dbg::log("已有输入框，跳过水印输入框");
            return;
        }
        crate::dbg::log("edit_watermark 进入");
        let hinstance = HINSTANCE(CANVAS_HINSTANCE as *mut _);
        let state_rc = match (&*(std::ptr::addr_of!(STATE_RC))).as_ref() {
            Some(rc) => rc.clone(),
            None => return,
        };
        let cur = {
            let sp = st_ptr();
            if sp.is_null() {
                "画屏点睛".to_string()
            } else {
                (*sp).borrow().watermark_text.clone()
            }
        };
        textedit::open_watermark(hinstance, &cur, state_rc);
    }
}

/// 水印是不是正开着（工具停在水印上）。
pub fn watermark_on() -> bool {
    let sp = st_ptr();
    if sp.is_null() {
        return false;
    }
    unsafe { (*sp).borrow().tool == Tool::Watermark }
}

/// 一键关掉水印：删掉那一份水印、工具回到「选择」，画布和别的图形原样留着。
///
/// 为什么要单独一条通道：水印工具下画布整窗穿透（这样鼠标能直接操作下层
/// 程序，能点浏览器输入框），右键根本收不到；以前想退出只能「点水印按钮 →
/// 把文字清空 → 回车」，绕且容易以为程序卡住了。现在是开关语义：
///   * 再点一次水印按钮 → 走这里，水印立刻消失、按钮熄灭；
///   * 按 Esc → 也走这里（比 exit_markup 整层隐藏画布轻得多）。
/// 关掉后 watermark_text 仍保留，下次点开输入框会带上次的文字，方便改。
pub fn close_watermark() {
    let sp = st_ptr();
    if sp.is_null() {
        return;
    }
    // 输入框还开着就先取消：否则它随后回车会把刚删掉的水印又铺回来。
    crate::textedit::cancel_watermark_open();
    let removed = {
        let mut st = unsafe { (*sp).borrow_mut() };
        let idx = st
            .shapes
            .iter()
            .rposition(|s| matches!(s, Shape::Watermark { .. }));
        let ok = match idx {
            Some(i) => remove_shape(&mut *st, i),
            None => false,
        };
        st.tool = Tool::Select;
        ok
    };
    // 回到普通标注态：画布重新接住鼠标（选择工具下不再整窗穿透）
    unsafe {
        CLICK_THROUGH = false;
    }
    crate::cursor::apply(Tool::Select);
    // 工具条高亮是从 state.tool 读的，改完必须重绘
    crate::toolbar::refresh();
    repaint_global();
    crate::dbg::logf!("一键关闭水印 removed={removed}");
}

/// 画布窗口（句柄随进程存活，不做显式销毁）
pub struct Canvas {
    hwnd: HWND,
}

impl Canvas {
    pub fn new(hinstance: HINSTANCE, state: Rc<RefCell<AppState>>) -> Result<Self> {
        unsafe {
            let class_name = w!("ScreenMarkerCanvas");
            let wc = WNDCLASSW {
                // CS_DBLCLKS 必须：否则双击只会收到两次 WM_LBUTTONDOWN，
                // 收不到 WM_LBUTTONDBLCLK，折线双击收尾 / 文字双击重编辑都会失效。
                style: CS_DBLCLKS,
                lpfnWndProc: Some(canvas_wndproc),
                hInstance: hinstance,
                hbrBackground: HBRUSH(ptr::null_mut()),
                hIcon: crate::appicon::shared(),

                lpszClassName: class_name,
                ..Default::default()
            };
            RegisterClassW(&wc);

            CANVAS_STATE_PTR = Rc::as_ptr(&state) as *const RefCell<AppState> as usize;
            STATE_RC = Some(state.clone());
            CANVAS_HINSTANCE = hinstance.0 as usize;

            // 初始就落在光标所在的那块屏上：多屏用户第一次唤出就能直接用
            let r = cursor_monitor_rect();
            let sw = (r.right - r.left).max(1);
            let sh = (r.bottom - r.top).max(1);
            SCR_X = r.left;
            SCR_Y = r.top;
            SCR_W = sw;
            SCR_H = sh;

            // 整屏一块 32 位 DIB 当帧缓冲，repaint 时靠 UpdateLayeredWindow 贴出去
            let f = match Frame::new(sw, sh) {
                Some(f) => f,
                None => return Err(Error::from_hresult(E_FAIL)),
            };
            FRAME_PTR = Box::into_raw(Box::new(f)) as usize;

            // NOACTIVATE：点了画布也不抢焦点，否则工具条与快捷键都会失灵。
            // 注意：不能加 WS_EX_TRANSPARENT —— 它会让整窗忽略形状、把**所有**
            // 鼠标事件穿透到下面（连画了内容的区域也无法点选）。逐像素穿透
            // 改由 WM_NCHITTEST 里按「命中像素 alpha」返回 HTTRANSPARENT 实现。
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class_name,
                w!("ScreenMarkerCanvas"),
                WS_POPUP,
                r.left,
                r.top,
                sw,
                sh,
                None,
                None,
                hinstance,
                None,
            )?;
            CANVAS_HWND = hwnd.0 as usize;

            crate::dbg::logf!(
                "画布初始化 ({SCR_X},{SCR_Y}) {SCR_W}x{SCR_H} dpi={}",
                screen_dpi()
            );
            {
                let mut cp = POINT::default();
                let _ = GetCursorPos(&mut cp);
                crate::dbg::logf!("光标位置 ({},{})", cp.x, cp.y);
            }

            // 初始不显示：没选工具时屏幕上只留一条工具条
            Ok(Canvas { hwnd })
        }
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }
}
