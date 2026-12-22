//! Slint platform backend for Kindles.
//!
//! # Usage
//!
//! ```text
//! slint::include_modules!();
//!
//! static DEFAULT_FONT: &[u8] = include_bytes!("../ui/MyFont.ttf");
//! static SERIF_FONT: &[u8] = include_bytes!("../ui/MySerif.ttf");
//!
//! fn main() {
//!     let backend = slint_backend_kindle::install(DEFAULT_FONT)
//!         .expect("failed to install Kindle backend");
//!     let app = AppWindow::new().expect("failed to create window");
//!     backend.register_font_from_memory(SERIF_FONT).expect("failed to register font");
//!     app.run().expect("event loop error");
//! }
//! ```

mod framebuffer;
pub(crate) mod platform;
mod power;
mod touch;
mod wakeup;

use platform::KindlePlatform;
use slint::platform::WindowAdapter;
use slint::platform::software_renderer::MinimalSoftwareWindow;
use std::cell::RefCell;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub(crate) type OnWakeCallback = Rc<RefCell<Option<Box<dyn FnMut()>>>>;

/// How often to wake from suspend-to-RAM and how long to stay awake afterwards.
///
/// Pass to [`KindleBackend::set_wake_schedule`] to opt in. Without it, the
/// backend never suspends the SoC — the event loop just blocks in `poll(2)`,
/// which is fine for plugged-in use but burns battery.
///
/// Touch activity during the awake window resets `stay_awake`, exactly like
/// the device's normal idle timer.
#[derive(Debug, Clone, Copy)]
pub struct WakeSchedule {
    /// Time between scheduled wakes from suspend.
    pub wake_interval: Duration,
    /// How long to stay awake after a wake or the last touch.
    pub stay_awake: Duration,
}

/// Typestate markers
pub struct NoSchedule;
pub struct Scheduled;

/// Returned by [`install`]. Use it to add more fonts and configure power.
///
/// A new backend is [`NoSchedule`]. Calling
/// [`set_wake_schedule`](KindleBackend::set_wake_schedule) turns it into a
/// [`Scheduled`] one, and only that form has
/// [`on_wake`](KindleBackend::on_wake) — so you can't set a wake callback
/// without first setting up a wake schedule.
pub struct KindleBackend<State = NoSchedule> {
    window: Rc<MinimalSoftwareWindow>,
    wake_schedule: Arc<Mutex<Option<WakeSchedule>>>,
    on_wake: OnWakeCallback,
    black_and_white: Arc<AtomicBool>,
    rotation: Arc<AtomicU32>,
    _state: PhantomData<State>,
}

impl<State> KindleBackend<State> {
    /// Add an extra font (TTF/OTF) from bytes.
    ///
    /// Call this **after** you've created your window (e.g. `AppWindow::new()`).
    /// Fonts can't be added before then because Slint hasn't set up its font
    /// system yet.
    pub fn register_font_from_memory(
        &self,
        data: &'static [u8],
    ) -> Result<(), slint::PlatformError> {
        self.window
            .renderer()
            .register_font_from_memory(data)
            .map_err(|e| slint::PlatformError::Other(format!("{e}")))
    }

    /// Render in **pure black and white** (bilevel) mode: force every pixel to
    /// pure black or white, with no grey levels at all. Useful on devices where
    /// greyscale rendering causes a flicker through black to be displayed.
    ///
    /// Off by default. A change takes effect on the next render, so set it
    /// before your first window draw, toggling it later only affects pixels
    /// redrawn after that.
    pub fn set_black_and_white(&self, enabled: bool) {
        self.black_and_white.store(enabled, Ordering::Relaxed);
    }

    /// Rotate the UI by 0, 90, 180 or 270 degrees relative to the starting orientation.
    pub fn set_rotation(&self, degrees: u32) {
        assert!(
            degrees.is_multiple_of(90),
            "rotation must be a multiple of 90 degrees, got {degrees}"
        );
        self.rotation.store(degrees % 360, Ordering::Relaxed);
    }

    /// Switch state, keeping the same internals.
    fn into_state<Next>(self) -> KindleBackend<Next> {
        KindleBackend {
            window: self.window,
            wake_schedule: self.wake_schedule,
            on_wake: self.on_wake,
            black_and_white: self.black_and_white,
            rotation: self.rotation,
            _state: PhantomData,
        }
    }
}

impl KindleBackend<NoSchedule> {
    /// Turn on the wake-from-suspend cycle.
    ///
    /// The device sleeps once your app has been idle for `stay_awake`, then
    /// wakes every `wake_interval` (or earlier, e.g. on a button press) so it
    /// can refresh.
    ///
    /// Returns a [`Scheduled`] backend that lets you set
    /// [`on_wake`](KindleBackend::on_wake).
    pub fn set_wake_schedule(self, schedule: WakeSchedule) -> KindleBackend<Scheduled> {
        *self.wake_schedule.lock().expect("wake schedule poisoned") = Some(schedule);
        self.into_state()
    }
}

impl KindleBackend<Scheduled> {
    /// Change the wake schedule.
    ///
    /// The new schedule takes effect the next time the device is awake (it
    /// can't be reached while asleep).
    pub fn set_wake_schedule(&self, schedule: WakeSchedule) {
        *self.wake_schedule.lock().expect("wake schedule poisoned") = Some(schedule);
    }

    /// Turn the wake cycle back off.
    ///
    /// Forgets the [`on_wake`](KindleBackend::on_wake) callback, since it can't
    /// fire anymore. Takes effect the next time the device is awake.
    pub fn clear_wake_schedule(self) -> KindleBackend<NoSchedule> {
        *self.wake_schedule.lock().expect("wake schedule poisoned") = None;
        *self.on_wake.borrow_mut() = None;
        self.into_state()
    }

    /// Run `callback` once each time the device wakes from a scheduled suspend.
    ///
    /// Fires on the event-loop (UI) thread, after resume but before the next
    /// render. The right place to refresh state that should be current when
    /// the screen redraws after waking up, like polling an HTTP API, reading a sensor, etc.
    /// Don't rely on a `slint::Timer` to align with `wake_interval`; Slint timers
    /// run on their own schedule and may fire before or after the wake.
    ///
    /// Replaces any previously-set callback. Not invoked on the initial start of the app.
    pub fn on_wake<F: FnMut() + 'static>(&self, callback: F) {
        *self.on_wake.borrow_mut() = Some(Box::new(callback));
    }
}

// ---- 全局上/下划手势 ----
//
// 为什么不写在 .slint 里：home/书本卡片都是 `TouchArea { clicked => ... }`，
// 卡片在**上层**，盖在整屏滑动手势之上——于是"在卡片上滑"完全没反应（真机上
// 就是这个现象：只有空白处能滑）。而 Slint 1.18 的 `pointer-event` 不支持
// "不感兴趣就往下传"（没有 EventResult），所以只能在这一层做：
//   * 记录按下点 → 抬起时算纵向位移；
//   * 够长 = 手势：**不发 PointerReleased**（否则卡片的 `clicked` 会跟着触发，
//     变成"滑一下顺手打开一本书"），改发 `PointerExited` 让 Slint 把这次按压
//     取消掉，然后回调应用层；
//   * 不够长 = 普通点击：原样转发。
thread_local! {
    static SWIPE_HANDLER: std::cell::RefCell<Option<Box<dyn Fn(Swipe)>>> =
        const { std::cell::RefCell::new(None) };
}

/// 一次滑动：位移 + 起点。应用层自己决定"横滑翻页 / 中间上滑弹菜单"。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Swipe {
    /// 水平位移，负数 = 手指向左。
    pub dx: i32,
    /// 垂直位移，负数 = 手指向上。
    pub dy: i32,
    /// 按下点（逻辑坐标，用来区分中间三分之一和两侧）。
    pub x: i32,
    pub y: i32,
    /// 横向位移是否大于纵向（已经判好的结果，省得应用层再算一遍）。
    pub horizontal: bool,
}

impl Swipe {
    /// 手指向左/向上 = "下一屏"。只对已经判过方向的手势有意义。
    pub fn next(&self) -> bool {
        if self.horizontal {
            self.dx < 0
        } else {
            self.dy < 0
        }
    }
}

/// 注册滑动手势回调（横滑、竖滑都在这里）。
///
/// 在 `ui.run()` 之前、同一个线程上注册；回调也在事件循环线程里被调用，
/// 所以闭包可以随便碰 `Rc`。
pub fn set_swipe_handler(f: impl Fn(Swipe) + 'static) {
    SWIPE_HANDLER.with(|h| *h.borrow_mut() = Some(Box::new(f)));
}

/// 一次长按：按下的位置（逻辑坐标）+ 档位。
///
/// 档位按按住时长递增（对齐 APK：字 → 半句 → 整句）：
/// 1 = 500ms（字/词）、2 = 1000ms（半句）、3 = 1500ms（整句）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LongPress {
    pub x: i32,
    pub y: i32,
    pub tier: u8,
}

thread_local! {
    static LONG_PRESS_HANDLER: std::cell::RefCell<Option<Box<dyn Fn(LongPress)>>> =
        const { std::cell::RefCell::new(None) };
}

/// 注册长按回调（按住不动 500ms）。和 `set_swipe_handler` 一样在 `ui.run()`
/// 之前、同一个线程上注册。
pub fn set_long_press_handler(f: impl Fn(LongPress) + 'static) {
    LONG_PRESS_HANDLER.with(|h| *h.borrow_mut() = Some(Box::new(f)));
}

pub(crate) fn fire_long_press(lp: LongPress) {
    LONG_PRESS_HANDLER.with(|h| {
        if let Some(f) = h.borrow().as_ref() {
            f(lp);
        }
    });
}

pub(crate) fn fire_swipe(sw: Swipe) {
    SWIPE_HANDLER.with(|h| {
        if let Some(f) = h.borrow().as_ref() {
            f(sw);
        }
    });
}

// ---- 全局点击（应用层做"左下角双击开关背光"等跨页面手势）----
//
// 为什么不在 .slint 里做：要让手势在所有页面生效，就必须在每页的控件
// **上层**放 TouchArea，但那会抢走左下角原有按钮（首页 tab 栏等）的点击。
// 在触摸层记录每次普通点击的按下点，应用层自己判断双击，单次点击仍然
// 原样交给 Slint。
thread_local! {
    static TAP_HANDLER: std::cell::RefCell<Option<Box<dyn Fn(Tap)>>> =
        const { std::cell::RefCell::new(None) };
}

/// 一次普通点击（没有变成滑动 / 长按）：按下点，逻辑坐标。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tap {
    pub x: i32,
    pub y: i32,
}

/// 注册点击回调（在 `ui.run()` 之前、同一个线程上注册）。
pub fn set_tap_handler(f: impl Fn(Tap) + 'static) {
    TAP_HANDLER.with(|h| *h.borrow_mut() = Some(Box::new(f)));
}

pub(crate) fn fire_tap(tap: Tap) {
    TAP_HANDLER.with(|h| {
        if let Some(f) = h.borrow().as_ref() {
            f(tap);
        }
    });
}

/// 下一帧画完就整屏刷新（`REFRESH_*` 策略用）。
///
/// 和 [`force_full_refresh`] 的区别：那个是"立刻发 ioctl"，刷的是**当前**
/// 屏幕上已有的内容；这个是"下一帧画完再刷"，刷的是**刚画好**的那一帧。
/// 翻页触发整屏刷新时必须用后者，否则闪的是上一页的残影。
static FULL_REFRESH_NEXT_FRAME: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub fn request_full_refresh() {
    FULL_REFRESH_NEXT_FRAME.store(true, std::sync::atomic::Ordering::SeqCst);
}

pub(crate) fn take_full_refresh_request() -> bool {
    FULL_REFRESH_NEXT_FRAME.swap(false, std::sync::atomic::Ordering::SeqCst)
}

/// 下一帧强制**整窗重绘**（但不用 GC16 黑闪，仍走局部无闪波形刷新整屏）。
///
/// 用于整屏模式切换（目录/笔记→正文、返回书架等）。Slint 的软件渲染器
/// 平时只重画 dirty 区域；条件组件整棵树替换时，残留的旧像素在墨水屏上
/// 看起来像旧文字叠在新页面上（真机反馈"目录跳转后文本像加粗变大，翻页
/// 回来才恢复"）。清掉渲染缓存后下一帧会把整屏重新写进 framebuffer，
/// 再交给 REAGL/GL16 整屏区域更新，不需要闪黑。
static FULL_REPAINT_NEXT_FRAME: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub fn request_full_repaint() {
    FULL_REPAINT_NEXT_FRAME.store(true, std::sync::atomic::Ordering::SeqCst);
}

pub(crate) fn take_full_repaint_request() -> bool {
    FULL_REPAINT_NEXT_FRAME.swap(false, std::sync::atomic::Ordering::SeqCst)
}

/// 锁屏时把触摸整体关掉（事件仍然从设备读走并丢弃，不交给 Slint）。
///
/// 为什么不让应用层每个回调各自判断：锁屏页盖住整个屏幕，任何漏判的回调
/// 都会在"锁着"的时候翻页/开书——**一个开关比几十个 if 可靠**。
pub fn set_touch_enabled(enabled: bool) {
    touch::set_enabled(enabled);
}

/// 当前触摸开关（默认开）。
pub fn touch_enabled() -> bool {
    touch::touch_enabled()
}

/// 让墨水屏做一次**整屏 GC16 刷新**（清残影）。
///
/// 只发一次 `MXCFB_SEND_UPDATE`，不改 framebuffer 内容——这就是 Kindle 上
/// "刷新屏幕"那个动作：屏幕内容不变，但用完整波形重画一遍，把局部刷新攒下的
/// 灰影清掉。自己开一次 `/dev/fb0`，跟渲染线程不共享状态。
pub fn force_full_refresh() -> std::io::Result<()> {
    let fb = framebuffer::Framebuffer::open()?;
    fb.refresh_full();
    Ok(())
}

/// 设置 RTC 唤醒闹钟（`+secs` 秒后）。挂起前调一下，即使没有按键也能
/// 定期醒来（电源键本来也能唤醒；这条是兜底）。
pub fn arm_wakealarm(secs: u64) -> std::io::Result<()> {
    let path = power::find_wakealarm()?;
    power::arm_wakealarm(&path, Duration::from_secs(secs.max(1)))
}

/// 立刻把 SoC 挂起（写 `/sys/power/state` = `mem`）。**阻塞**直到被唤醒
/// （电源键 / RTC alarm）。失败（比如模拟器没建模 suspend）只返回错误，
/// 调用方可以继续跑。
pub fn suspend_to_ram() -> std::io::Result<()> {
    power::suspend_to_mem()
}

/// Set up the Kindle backend and use `font_data` as the default font.
///
/// You **must** pass a font. The Kindle doesn't ship any usable system fonts,
/// so without one Slint will crash the first time it tries to draw text.
/// We write the font to a temp file and point Slint at it through an
/// environment variable so it gets used everywhere a font is needed.
///
/// Call this once at startup, before creating any windows. Use the returned
/// [`KindleBackend`] to add more fonts later.
///
/// # Errors
///
/// Fails if the temp file can't be written, or if Slint already has a
/// platform set up.
pub fn install(font_data: &[u8]) -> Result<KindleBackend, slint::PlatformError> {
    let path = std::env::temp_dir().join("slint-kindle-default.ttf");
    std::fs::write(&path, font_data)
        .map_err(|e| slint::PlatformError::Other(format!("failed to stage default font: {e}")))?;

    // SAFETY: install() runs once at startup before any threads exist, so nothing else can read this env var at the same time.
    unsafe {
        std::env::set_var("SLINT_DEFAULT_FONT", &path);
    }
    install_platform()
}

/// Same as [`install`], but does not stage a default font file / set
/// `SLINT_DEFAULT_FONT`.
///
/// Use this together with Slint 1.19's
/// `slint::fontique_012::set_shared_collection()` when fonts are already
/// registered in memory. On Kindle this skips writing ~10 MB to `/tmp` and
/// skips system font discovery entirely.
///
/// # Errors
///
/// Fails if Slint already has a platform set up.
pub fn install_without_default_font() -> Result<KindleBackend, slint::PlatformError> {
    install_platform()
}

fn install_platform() -> Result<KindleBackend, slint::PlatformError> {
    let wake_schedule = Arc::new(Mutex::new(None));
    let on_wake: OnWakeCallback = Rc::new(RefCell::new(None));
    let black_and_white = Arc::new(AtomicBool::new(false));
    let rotation = Arc::new(AtomicU32::new(0));
    let platform = KindlePlatform::new(
        wake_schedule.clone(),
        on_wake.clone(),
        black_and_white.clone(),
        rotation.clone(),
    )
    .map_err(|e| slint::PlatformError::Other(format!("failed to init Kindle platform: {e}")))?;
    let window = platform.window.clone();
    slint::platform::set_platform(Box::new(platform))
        .map_err(|e| slint::PlatformError::Other(format!("{e}")))?;
    Ok(KindleBackend {
        window,
        wake_schedule,
        on_wake,
        black_and_white,
        rotation,
        _state: PhantomData,
    })
}
