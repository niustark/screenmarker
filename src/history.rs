//! 撤销 / 重做历史。
//!
//! 每一步保存「操作之前」的完整图元列表快照：撤销 = 拿快照整体换回当前状态，
//! 重做再反向换一次。两边都用 `std::mem::replace` 交换所有权，**不复制**图形
//! 数据，所以 redo 栈几乎不额外占内存（只有每步约 40 字节的壳）。
//!
//! 内存控制：
//!   * 单栈最多 [`MAX_STEPS`] 步，超了从最旧的开始丢；
//!   * 栈内「笔迹顶点」总数另有 [`MAX_POINTS`] 上限，满屏手绘也顶不爆内存；
//!   * 马赛克的 pixmap 用 Rc 共享（见 shape.rs），克隆快照不复制那几 MB 像素。

#![allow(dead_code)]

use crate::shape::{AppState, Shape};
use std::ptr::addr_of_mut;

/// 撤销 / 重做各自保留的最大步数。
/// 两边共享同一份预算：一次撤销只是把快照从 undo 栈挪到 redo 栈，不是复制。
pub const MAX_STEPS: usize = 50;
/// 单个栈内「笔迹顶点」总数上限（Point 8 字节，30 万点 ≈ 2.4 MB）
const MAX_POINTS: usize = 300_000;
/// 连续微调（滚轮缩放、拖滑块、橡皮擦划过）合并成一步的时间窗
const COALESCE_MS: u128 = 700;

/// 合并用的操作类别（同类别且在时间窗内的重复压栈会被吞掉）
pub const K_ERASE: u8 = 1;
pub const K_WHEEL: u8 = 2;
pub const K_STYLE: u8 = 3;

struct Snap {
    shapes: Vec<Shape>,
    number_counter: i32,
    /// 这份快照里笔迹顶点的总数，用来算内存预算
    points: usize,
    /// 这一步是哪类操作留下的（见 TAG_*）。撤销时靠它判断
    /// 「能不能只退最后一个折线段」而不是整条回退。
    tag: u8,
    /// 橡皮擦的擦除记录。图元不会被删掉，撤销「擦除」全靠它回退，
    /// 所以它必须跟 shapes 一起进快照。
    erasures: Vec<crate::canvas::EraseStroke>,
}

/// 折线落定那一步。带着这个标记，撤销才会先尝试「只退最后一段」。
pub const TAG_POLY: u8 = 1;

static mut UNDO: Option<Vec<Snap>> = None;
static mut REDO: Option<Vec<Snap>> = None;
static mut COALESCE_KEY: u8 = 0;
static mut COALESCE_AT: u128 = 0;

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

#[allow(static_mut_refs)]
fn undo_stack() -> &'static mut Vec<Snap> {
    unsafe {
        let p = addr_of_mut!(UNDO);
        if (*p).is_none() {
            *p = Some(Vec::new());
        }
        (*p).as_mut().unwrap()
    }
}

#[allow(static_mut_refs)]
fn redo_stack() -> &'static mut Vec<Snap> {
    unsafe {
        let p = addr_of_mut!(REDO);
        if (*p).is_none() {
            *p = Some(Vec::new());
        }
        (*p).as_mut().unwrap()
    }
}

fn points_of(shapes: &[Shape]) -> usize {
    shapes
        .iter()
        .map(|s| match s {
            Shape::Freehand { points, .. } | Shape::Polyline { points, .. } => points.len(),
            _ => 1,
        })
        .sum()
}

fn snap_of(shapes: Vec<Shape>, number_counter: i32, tag: u8) -> Snap {
    snap_of_with(shapes, number_counter, tag, crate::canvas::erase_save())
}

fn snap_of_with(
    shapes: Vec<Shape>,
    number_counter: i32,
    tag: u8,
    erasures: Vec<crate::canvas::EraseStroke>,
) -> Snap {
    let points = points_of(&shapes);
    Snap {
        shapes,
        number_counter,
        points,
        tag,
        erasures,
    }
}

/// 步数与顶点数双重裁剪：从最旧的开始丢
fn trim(s: &mut Vec<Snap>) {
    while s.len() > MAX_STEPS {
        s.remove(0);
    }
    let mut total: usize = s.iter().map(|x| x.points).sum();
    while s.len() > 1 && total > MAX_POINTS {
        total -= s[0].points;
        s.remove(0);
    }
}

fn record(st: &AppState, tag: u8) {
    let sn = snap_of(st.shapes.clone(), st.number_counter, tag);
    let s = undo_stack();
    s.push(sn);
    trim(s);
    // 新的操作分支出现，原来的重做链作废
    redo_stack().clear();
    unsafe {
        COALESCE_KEY = 0;
    }
}

/// 记录一步「操作前」快照。调用时**不能**已经改过 shapes。
pub fn push(st: &AppState) {
    record(st, 0);
}

/// 同 [`push`]，但带上操作类别（目前只有折线落定用得上）
pub fn push_tagged(st: &AppState, tag: u8) {
    record(st, tag);
}

/// 同 [`push`]，但先把「当前状态」按 patch 改回操作前再存。
///
/// 拖动 / 缩放这类操作在松手前不知道会不会真的改动，等第一次真正改变时
/// 才补记历史：那时 shapes 已经被改过了，用起始副本 `EDIT_BASE` 把被动的
/// 那一个图元换回去，就能还原出「按下之前」的样子，而不必在按下时就克隆
/// 整份列表（单击选中不该产生一步历史）。
pub fn push_patched<F: FnOnce(&mut Vec<Shape>)>(st: &AppState, patch: F) {
    let mut shapes = st.shapes.clone();
    patch(&mut shapes);
    let sn = snap_of(shapes, st.number_counter, 0);
    let s = undo_stack();
    s.push(sn);
    trim(s);
    redo_stack().clear();
    unsafe {
        COALESCE_KEY = 0;
    }
}

/// 连续微调合并：同一 key 在 [`COALESCE_MS`] 内的重复调用只记第一步。
///
/// 滚轮一格格转、滑块一路拖、橡皮擦一路划，都只该算「一步」；
/// 否则 50 步历史会被一次连续操作瞬间填满。
pub fn push_coalesced(st: &AppState, key: u8) {
    let now = now_ms();
    unsafe {
        if COALESCE_KEY == key && now.wrapping_sub(COALESCE_AT) < COALESCE_MS {
            return;
        }
    }
    push(st);
    unsafe {
        COALESCE_KEY = key;
        COALESCE_AT = now_ms();
    }
}

/// 撤销一步。成功时把「撤销前的状态」挪进重做栈。
pub fn undo(st: &mut AppState) -> bool {
    let sn = match undo_stack().pop() {
        Some(x) => x,
        None => return false,
    };
    let old_shapes = std::mem::replace(&mut st.shapes, sn.shapes);
    let old_counter = std::mem::replace(&mut st.number_counter, sn.number_counter);
    let old_er = crate::canvas::erase_save();
    crate::canvas::erase_restore(sn.erasures);
    let r = redo_stack();
    r.push(snap_of_with(old_shapes, old_counter, sn.tag, old_er));
    trim(r);
    unsafe {
        COALESCE_KEY = 0;
    }
    true
}

/// 重做一步。成功时把「重做前的状态」挪回撤销栈。
pub fn redo(st: &mut AppState) -> bool {
    let sn = match redo_stack().pop() {
        Some(x) => x,
        None => return false,
    };
    let old_shapes = std::mem::replace(&mut st.shapes, sn.shapes);
    let old_counter = std::mem::replace(&mut st.number_counter, sn.number_counter);
    let old_er = crate::canvas::erase_save();
    crate::canvas::erase_restore(sn.erasures);
    let u = undo_stack();
    u.push(snap_of_with(old_shapes, old_counter, sn.tag, old_er));
    trim(u);
    unsafe {
        COALESCE_KEY = 0;
    }
    true
}

/// 栈顶那一步的操作类别（没有历史时返回 None）
pub fn top_tag() -> Option<u8> {
    undo_stack().last().map(|x| x.tag)
}

/// 把「当前状态」直接压进重做栈（不经过撤销）。
///
/// 给「折线只退最后一段」这种局部撤销用：局部改动不进撤销栈，
/// 但要保证能重做回来，于是先把改动前的完整状态存进重做栈。
pub fn push_redo_state(st: &AppState, tag: u8) {
    let r = redo_stack();
    r.push(snap_of(st.shapes.clone(), st.number_counter, tag));    trim(r);
    unsafe {
        COALESCE_KEY = 0;
    }
}

/// 丢掉栈顶那一步。
///
/// 用在「状态已经手动退回到该快照的样子」时 —— 折线整条退没了，屏幕
/// 就等于「画这条折线之前」，这一步历史再留着只会让下一次撤销空按一次。
pub fn pop_undo_top() {
    undo_stack().pop();
    unsafe {
        COALESCE_KEY = 0;
    }
}

pub fn can_undo() -> bool {
    !undo_stack().is_empty()
}

pub fn can_redo() -> bool {
    !redo_stack().is_empty()
}

/// 清空两条历史（清屏到底 / 换一屏重新开始时用）
pub fn clear() {
    undo_stack().clear();
    redo_stack().clear();
    unsafe {
        COALESCE_KEY = 0;
    }
}