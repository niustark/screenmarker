// 版本检查（第一档）：只做「发现新版本 → 提示 → 点一下用浏览器打开下载页」。
//
// 不做自替换：没有代码签名的情况下，改自己的 exe 名字、重启、提权那套
// 极容易被杀软拦下来，用户看到的会是「更新完了程序没了」。
//
// 设计取舍：
//   * 每次启动只查一次（延迟 10 秒，避开用户刚按快捷键那一下），不周期轮询
//   * 结果只放内存，不往磁盘写任何东西（不落缓存、不留日志、不记「已提示过」）
//   * 网络走 WinINet + INTERNET_OPEN_TYPE_DIRECT（绕过系统代理，本机那种
//     127.0.0.1:10808 代理一挂，走预配置代理的请求就会卡死到超时）
//   * 单点失败不重试，几个地址都不通就静默算了 —— 更新检查不该影响主功能
//   * 版本比较按整数分段（字符串比较会把 0.10.0 判成比 0.9.0 小）
//   * 下载页地址来自远端 version.json 的 url 字段，不写死在 exe 里，
//     这样以后换下载站（蓝奏云 / GitHub / 官网）不用重新发版

#![allow(dead_code)]

use std::sync::Mutex;
use std::time::Duration;

use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Networking::WinInet::*;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::*;

/// 后台线程查完版本后，用这条消息叫工具条重新布局 / 重绘
pub const WM_APP_UPDATE: u32 = WM_APP + 3;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// 默认下载页：远端 json 没给 url 字段时用它（带 pwd 参数，打开即免输提取码）
const DEFAULT_URL: &str = "https://niu19.lanzoue.com/b00b61w4qh?pwd=9527#9527";

/// 版本清单地址，按顺序试；第一个能解析出 version 的就算命中。
/// 顺序有讲究：raw / fastly / cdn 三个里 fastly 有长缓存，放后面当兜底。
const SOURCES: &[&str] = &[
    "https://raw.githubusercontent.com/niustark/screenmarker/main/version.json",
    "https://fastly.jsdelivr.net/gh/niustark/screenmarker@main/version.json",
    "https://cdn.jsdelivr.net/gh/niustark/screenmarker@main/version.json",
];

/// GitHub API：最新 Release 的 tag 名（接口本身不缓存，返回的新版本号最可信）
const GH_LATEST_API: &str = "https://api.github.com/repos/niustark/screenmarker/releases/latest";

/// 首次检查的延迟：程序刚起来时用户正在按快捷键，别和它抢
const FIRST_DELAY_SECS: u64 = 10;
/// 单次请求的连接 / 读取超时
const TIMEOUT_MS: u32 = 8000;

#[derive(Clone, Default)]
struct Info {
    version: String,
    url: String,
}

/// 待提示的新版本；None = 没有新版（或本次已点过）
static CUR: Mutex<Option<Info>> = Mutex::new(None);

fn lock() -> std::sync::MutexGuard<'static, Option<Info>> {
    CUR.lock().unwrap_or_else(|e| e.into_inner())
}

/// 有没有新版可提示（工具条布局、绘制、命中测试都问这一句）
pub fn has_update() -> bool {
    !matches!(lock().as_ref(), None)
}

/// 横幅文案
pub fn banner_text() -> Option<String> {
    lock().as_ref().map(|i| match i.version.as_str() {
        "" => "发现新版本 · 点击下载".to_string(),
        v => format!("发现新版本 v{v} · 点击下载"),
    })
}

/// 用户点了横幅：用默认浏览器打开下载页，然后收起提示（本次运行不再打扰）
pub fn open_download_page() {
    let url = {
        let mut g = lock();
        let url = g
            .as_ref()
            .map(|i| i.url.clone())
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| DEFAULT_URL.to_string());
        *g = None;
        url
    };
    unsafe {
        let h = HSTRING::from(url.as_str());
        let r = ShellExecuteW(
            HWND::default(),
            w!("open"),
            PCWSTR(h.as_ptr()),
            None,
            None,
            SW_SHOWNORMAL,
        );
        crate::dbg::logf!("打开下载页 {url} → {}", r.0 as isize);
    }
}

// ---------- 版本比较 ----------

fn parse_ver(s: &str) -> (u64, u64, u64) {
    let s = s.trim().trim_start_matches(['v', 'V']);
    let mut parts = s.split('.');
    let a = parts.next().unwrap_or("0");
    let b = parts.next().unwrap_or("0");
    let c = parts.next().unwrap_or("0");
    // 尾部可能带 -beta 之类，只取前导数字
    let num = |x: &str| -> u64 {
        let d: String = x.chars().take_while(|c| c.is_ascii_digit()).collect();
        d.parse().unwrap_or(0)
    };
    (num(a), num(b), num(c))
}

fn is_newer(remote: &str, local: &str) -> bool {
    parse_ver(remote) > parse_ver(local)
}

// ---------- 极简 JSON 取值（只认我们自己写的那几个字段） ----------

fn json_str(src: &str, key: &str) -> Option<String> {
    let k = format!("\"{key}\"");
    let start = src.find(&k)? + k.len();
    let rest = &src[start..];
    let colon = rest.find(':')?;
    let rest = rest[colon + 1..].trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

// ---------- 网络 ----------

unsafe fn http_get(url: &str) -> Option<String> {
    let agent = HSTRING::from(format!("ScreenMarker/{}", VERSION));
    let hi = InternetOpenW(
        &agent,
        INTERNET_OPEN_TYPE_DIRECT.0,
        PCWSTR::null(),
        PCWSTR::null(),
        0,
    );
    if hi.is_null() {
        return None;
    }
    let t = TIMEOUT_MS;
    let _ = InternetSetOptionW(
        Some(hi),
        INTERNET_OPTION_CONNECT_TIMEOUT,
        Some(&t as *const u32 as *const core::ffi::c_void),
        4,
    );
    let _ = InternetSetOptionW(
        Some(hi),
        INTERNET_OPTION_RECEIVE_TIMEOUT,
        Some(&t as *const u32 as *const core::ffi::c_void),
        4,
    );

    let hurl = HSTRING::from(url);
    let hf = InternetOpenUrlW(
        hi,
        &hurl,
        None,
        INTERNET_FLAG_RELOAD | INTERNET_FLAG_NO_UI | INTERNET_FLAG_NO_CACHE_WRITE,
        0,
    );
    if hf.is_null() {
        let _ = InternetCloseHandle(hi);
        return None;
    }

    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let mut got = 0u32;
        if InternetReadFile(
            hf,
            chunk.as_mut_ptr() as *mut core::ffi::c_void,
            chunk.len() as u32,
            &mut got,
        )
        .is_err()
        {
            break;
        }
        if got == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..got as usize]);
        // 版本清单就几百字节，防止被代理页 / 错误页灌爆
        if buf.len() > 64 * 1024 {
            break;
        }
    }
    let _ = InternetCloseHandle(hf);
    let _ = InternetCloseHandle(hi);
    if buf.is_empty() {
        None
    } else {
        Some(String::from_utf8_lossy(&buf).into_owned())
    }
}

/// 清单里给的地址可能被人手误写错 / 是 CDN 缓存的旧值（不带 pwd 的老链接）。
/// 只认带 pwd= 的蓝奏云链接，其余情况一律用内置的默认下载页，
/// 保证「点开就是要输密码那个页面」这件事不会因为远端数据出问题而失灵。
fn pick_url(j: Option<String>) -> String {
    j.filter(|u| u.contains("pwd="))
        .unwrap_or_else(|| DEFAULT_URL.to_string())
}

/// 真正的检查。返回 Some(Info) = 有新版本。
fn fetch_latest() -> Option<Info> {
    // CDN 会缓存清单（jsdelivr / fastly 都是几分钟到几小时），发版后一段时间内
    // 拿到的可能还是旧内容（版本号和 url 都是旧的）。每次启动带一个一次性参数，
    // 并且把「不带缓存的 GitHub API」排在最前，尽量避免拿到过期答案。
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    // 1) GitHub API：最新 Release 的 tag 就是真正的版本号，接口不缓存
    if let Some(body) = unsafe { http_get(&format!("{GH_LATEST_API}?t={stamp}")) } {
        if let Some(tag) = json_str(&body, "tag_name") {
            let ver = tag.trim().trim_start_matches(['v', 'V']).to_string();
            if !ver.is_empty() {
                crate::dbg::logf!("版本检查：API → {ver}（本地 {VERSION}）");
                if !is_newer(&ver, VERSION) {
                    return None;
                }
                // 下载页固定走内置的带密码链接
                return Some(Info {
                    version: ver,
                    url: DEFAULT_URL.to_string(),
                });
            }
        }
    }

    // 2) API 不通（限流 / 被墙）时退回清单文件
    for src in SOURCES {
        let url = format!("{src}?t={stamp}");
        let body = match unsafe { http_get(&url) } {
            Some(b) => b,
            None => {
                crate::dbg::logf!("版本检查：拉取失败 {src}");
                continue;
            }
        };
        let ver = match json_str(&body, "version") {
            Some(v) if !v.trim().is_empty() => v.trim().to_string(),
            // 地址通了但内容不是我们的清单（比如 CDN 返回 404 页面）
            _ => {
                crate::dbg::logf!("版本检查：清单无 version 字段 {src}");
                continue;
            }
        };
        crate::dbg::logf!("版本检查：{src} → {ver}（本地 {VERSION}）");
        // 清单通了说明这就是答案：没有新版就不必再试别的源
        if !is_newer(&ver, VERSION) {
            return None;
        }
        let u = pick_url(json_str(&body, "url"));
        return Some(Info { version: ver, url: u });
    }
    None
}

// ---------- 对外入口 ----------

/// 启动时调一次（传入工具条窗口，查完用它投递 WM_APP_UPDATE）。
/// 只查一次，不周期轮询，也不往磁盘写任何东西。
pub fn start(toolbar_hwnd: HWND) {
    let hwnd = toolbar_hwnd.0 as usize;
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(FIRST_DELAY_SECS));
        let found = fetch_latest();
        let Some(info) = found else { return };
        *lock() = Some(info);
        unsafe {
            let _ = PostMessageW(
                HWND(hwnd as *mut core::ffi::c_void),
                WM_APP_UPDATE,
                WPARAM(0),
                LPARAM(0),
            );
        }
    });
}
