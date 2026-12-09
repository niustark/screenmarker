// canvas::draw —— 从 canvas.rs 拆出的 draw 部分。
use super::*;

// 绘制中的临时状态
pub(crate) static mut CURRENT_DRAWING: Option<Shape> = None;
pub(crate) static mut CURRENT_POLY: Vec<Point> = Vec::new();
pub(crate) static mut DRAW_START: Option<Point> = None;
/// 画笔 / 荧光笔：按下只是「起笔」，光标离起点超过这个距离才真正生成笔迹。
/// 单击（或按下时手抖一两像素）不会留下一个孤立的小点 / 色斑。
pub(crate) const FREEHAND_MIN_DRAG: f32 = 4.0;
/// 折线橡皮筋：光标位置，用来画「上一个顶点 → 光标」的预览线
pub(crate) static mut POLY_RUBBER: Option<Point> = None;
/// 本次笔迹是不是「右键拖出来的虚线」。画笔工具按住右键开始一笔时置 true，
/// 松手（及任何别的工具按下左键）就清掉。
pub(crate) static mut DASH_STROKE: bool = false;

pub(crate) fn begin_draw(st: &mut AppState, p: Point) {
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
                // 右键起笔 = 虚线箭头（杆虚线、箭头实心）
                dashed: DASH_STROKE,
            }),
            Tool::Wavy => Some(Shape::Wavy {
                p1: p,
                p2: p,
                color: st.color,
                width: st.width,
            }),
            Tool::Spotlight => Some(Shape::Spotlight {
                // 跟矩形一样按住拖出一个框；松手时太小会被丢掉
                rect: Rect {
                    x: p.x,
                    y: p.y,
                    w: 0.0,
                    h: 0.0,
                },
                corner: SPOT_CORNER,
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

pub(crate) fn update_draw(st: &mut AppState, p: Point) {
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
                        // 右键起笔 = 虚线（Shift + 右键则是一条直虚线，见下面 update）
                        dashed: DASH_STROKE,
                    });
                }
            }
            return;
        }
        if let Some(sh) = &mut CURRENT_DRAWING {
            match sh {
                Shape::Freehand { points, .. } => {
                    // 按住 Shift = 画直线：只保留起点和当前点，中间的点全丢掉。
                    // 松手前松开 Shift 的话，从当前点接着按自由笔画继续。
                    if shift_down() {
                        if points.len() >= 2 {
                            points.truncate(1);
                        }
                        points.push(p);
                    } else {
                        points.push(p);
                    }
                }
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
                Shape::Spotlight { rect, .. } => {
                    if let Some(start) = DRAW_START {
                        *rect = Rect::from_points(start, p);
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

pub(crate) fn end_draw(st: &mut AppState, p: Point) {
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
            Shape::Spotlight { rect, .. } => rect.w > 6.0 && rect.h > 6.0,
            Shape::Magnifier { radius, .. } => *radius > 10.0,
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
                    let block = mosaic_block(st.width);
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

pub(crate) fn finalize_poly(st: &mut AppState) {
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
