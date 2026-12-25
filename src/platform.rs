use std::os::fd::AsRawFd;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use slint::Rgb8Pixel;
use slint::platform::software_renderer::{
    MinimalSoftwareWindow, RenderingRotation, RepaintBufferType,
};
use slint::platform::{EventLoopProxy, Platform, PlatformError, WindowAdapter};

use crate::framebuffer::{self, Framebuffer};
use crate::power::{arm_wakealarm, find_wakealarm, suspend_to_mem};
use crate::touch::{TouchInput, has_accelerometer};
use crate::wakeup::{self, KindleEventLoopProxy, Queue, Wakeup};
use crate::{OnWakeCallback, WakeSchedule};

// Animations get redrawn at most ~30 fps. E-ink can't keep up with anything
// faster, so quicker wakes would just waste battery.
const ANIMATION_FRAME: Duration = Duration::from_millis(33);
/// 触摸 fd 死掉后隔多久重开一次。
const TOUCH_REOPEN_AFTER: Duration = Duration::from_secs(4);

/// 帧号：`KINDLE_FB_DEBUG=1` 时每帧打一行（排查"翻页闪两次/闪一下再画"用）。
static FRAME: AtomicU32 = AtomicU32::new(0);

pub(crate) struct KindlePlatform {
    pub(crate) window: Rc<MinimalSoftwareWindow>,
    start: Instant,
    /// 进程启动时的 CLOCK_BOOTTIME（含挂起时间的单调时钟）。
    start_boot: Duration,
    queue: Queue,
    wakeup: Wakeup,
    quit_flag: Arc<AtomicBool>,
    pub(crate) wake_schedule: Arc<Mutex<Option<WakeSchedule>>>,
    pub(crate) on_wake: OnWakeCallback,
    black_and_white: Arc<AtomicBool>,
    rotation: Arc<AtomicU32>,
}

impl KindlePlatform {
    pub(crate) fn new(
        wake_schedule: Arc<Mutex<Option<WakeSchedule>>>,
        on_wake: OnWakeCallback,
        black_and_white: Arc<AtomicBool>,
        rotation: Arc<AtomicU32>,
    ) -> std::io::Result<Self> {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
        let wakeup = wakeup::make_wakeup()?;
        Ok(Self {
            window,
            start: Instant::now(),
            start_boot: boottime().unwrap_or_default(),
            queue: Arc::new(Mutex::new(Vec::new())),
            wakeup,
            quit_flag: Arc::new(AtomicBool::new(false)),
            wake_schedule,
            on_wake,
            black_and_white,
            rotation,
        })
    }

    /// Suspend the device to RAM once it's been idle for `stay_awake` with no
    /// pending work, then arm the wakealarm to bring it back. Returns `true`
    /// if a suspend cycle ran (the caller should restart the event loop).
    fn suspend_if_idle(
        &self,
        frame_buffer: &Framebuffer,
        wakealarm: Option<&Path>,
        last_interaction: &mut Instant,
    ) -> bool {
        let (Some(schedule), Some(wakealarm_path)) = (
            *self.wake_schedule.lock().expect("wake schedule poisoned"),
            wakealarm,
        ) else {
            return false;
        };

        // Pending Slint timers don't block suspend: they'll just fire on
        // resume (a 1 Hz clock timer would otherwise pin the device awake).
        let nothing_pending = !self.window.has_active_animations()
            && self
                .queue
                .lock()
                .expect("event loop closure queue poisoned")
                .is_empty();
        if last_interaction.elapsed() < schedule.stay_awake || !nothing_pending {
            return false;
        }

        frame_buffer.wait_for_update_complete();

        // If arming fails we still suspend, sleeping to save battery is better than
        // staying awake.
        if let Err(e) = arm_wakealarm(wakealarm_path, schedule.wake_interval) {
            log::error!(
                "failed to arm RTC wakealarm: {e}; device may only wake on user input this cycle"
            );
        }
        if let Err(e) = suspend_to_mem() {
            log::error!("suspend-to-RAM failed: {e}");
        }

        // Start a fresh stay_awake window so the consumer's app
        // gets at least that long to react.
        *last_interaction = Instant::now();
        // Fire the consumer's on-wake callback (if any) before any rendering
        // this cycle, so e.g. an HTTP poll runs before the next draw shows
        // stale data.
        if let Some(callback) = self.on_wake.borrow_mut().as_mut() {
            callback();
        }
        true
    }
}

impl Platform for KindlePlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.window.clone())
    }

    fn duration_since_start(&self) -> Duration {
        // 用 CLOCK_BOOTTIME（把挂起时间也算进单调时钟）：`Instant` 是
        // CLOCK_MONOTONIC，**休眠期间不走**，于是 resume 后 Slint 觉得"没过
        // 多久"，所有挂起前定的定时器（解锁超时、心跳等）都得再等一整轮。
        match boottime() {
            Some(now) => now.saturating_sub(self.start_boot),
            None => self.start.elapsed(),
        }
    }

    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        Some(Box::new(KindleEventLoopProxy {
            queue: self.queue.clone(),
            write_fd: self.wakeup.write.clone(),
            quit_flag: self.quit_flag.clone(),
        }))
    }

    fn run_event_loop(&self) -> Result<(), PlatformError> {
        let mut frame_buffer = Framebuffer::open()
            .map_err(|e| PlatformError::Other(format!("failed to open /dev/fb0: {e}")))?;

        // 触摸打不开不该是致命错误：真机上事件节点可能还没建好（启动竞态）、
        // 或者被别的进程占了。宁可"能看不能点"，也别整块白屏退出。
        let (mut touch_input, mut touch_alive) =
            match TouchInput::open(frame_buffer.width, frame_buffer.height) {
                Ok(t) => (t, true),
                Err(e) => {
                    log::warn!("failed to open touch input: {e}；继续运行，但没有触摸输入");
                    (TouchInput::none(), false)
                }
            };

        // 面板几何打一行日志：非 1072×1448 的设备上，我们的界面（按 PW3 的
        // 1072×1448 绝对坐标画的）会被裁/留白，这行是判断依据。
        eprintln!(
            "[{}] [fb] 面板 {}×{}（界面按 1072×1448 设计）",
            hms(),
            frame_buffer.width,
            frame_buffer.height
        );
        frame_buffer.fill(0xff);
        frame_buffer.refresh_full();

        let width = frame_buffer.width as usize;
        let mut rgb_buffer = vec![Rgb8Pixel::default(); width * frame_buffer.height as usize];
        let mut gray_buffer = vec![0u8; width];


        let render_offset = launch_render_offset();
        let add_launch_offset = |app_rotation: u32| (app_rotation + render_offset) % 360;
        // 90 or 270 rotated window is landscape mode
        let (panel_width, panel_height) = (frame_buffer.width, frame_buffer.height);
        let window_size = |app_rotation: u32| {
            if add_launch_offset(app_rotation).is_multiple_of(180) {
                slint::PhysicalSize::new(panel_width, panel_height)
            } else {
                slint::PhysicalSize::new(panel_height, panel_width)
            }
        };
        let mut applied_rotation = self.rotation.load(Ordering::Relaxed);
        self.window.set_size(window_size(applied_rotation));

        let wakeup_read_fd = self.wakeup.read.as_raw_fd();

        // Wakealarm path is probed once. If the device doesn't expose one
        // (e.g. running on a dev host), the suspend cycle stays disabled even
        // if a schedule is configured.
        let wakealarm = find_wakealarm().ok();
        let mut last_interaction = Instant::now();
        // 触摸 fd 死掉（uinput 注入器退出、设备节点重建、驱动重绑定）后，
        // 隔一会儿重新打开一次——否则整个 app 会变成"能看不能点"，
        // 在用户眼里就是"卡住了"（实测踩到过两次）。
        // 启动时没打开也要重试：injected `KINDLE_TOUCH_DEVICE` 可能已销毁，
        // 或真机上触摸节点晚于进程出现（reopen 会忽略 env、找面板自己的设备）。
        let mut touch_retry_at: Option<Instant> = if touch_alive {
            None
        } else {
            Some(Instant::now() + TOUCH_REOPEN_AFTER)
        };
        // 触摸 fd 可能在运行中消失（模拟器里的注入器退出）；置 false 后不再 poll 它。


        loop {
            // A suspend cycle restarts the loop with a fresh stay-awake window.
            if self.suspend_if_idle(&frame_buffer, wakealarm.as_deref(), &mut last_interaction) {
                continue;
            }

            // Wait for touch event or wakeup from application thread.
            // -1 means "wait forever," which lets the CPU go to sleep.
            let timeout_ms: libc::c_int = match (
                self.window.has_active_animations(),
                slint::platform::duration_until_next_timer_update(),
            ) {
                (true, Some(d)) => duration_to_ms(d.min(ANIMATION_FRAME)),
                (true, None) => duration_to_ms(ANIMATION_FRAME),
                (false, Some(d)) => duration_to_ms(d),
                (false, None) => -1,
            };
            // 触摸死掉时定期醒来重试（最多 2 秒一次）。
            let timeout_ms = if !touch_alive && touch_retry_at.is_some() {
                let ms = duration_to_ms(std::time::Duration::from_secs(2));
                if timeout_ms < 0 {
                    ms
                } else {
                    timeout_ms.min(ms)
                }
            } else {
                timeout_ms
            };
            // 手指按着等长按的时候必须定期醒来（长按判定在 `touch.poll` 里）。
            let timeout_ms = match touch_input.next_timeout() {
                Some(d) => {
                    let ms = duration_to_ms(d);
                    if timeout_ms < 0 {
                        ms
                    } else {
                        timeout_ms.min(ms)
                    }
                }
                None => timeout_ms,
            };

            if !touch_alive {
                if let Some(at) = touch_retry_at {
                    if Instant::now() >= at {
                        match TouchInput::reopen(frame_buffer.width, frame_buffer.height) {
                            Ok(t) => {
                                log::warn!("touch 设备已重新打开，恢复触摸输入");
                                touch_input = t;
                                touch_alive = true;
                            }
                            Err(e) => log::debug!("touch 重开失败：{e}"),
                        }
                        touch_retry_at = Some(Instant::now() + TOUCH_REOPEN_AFTER);
                    }
                }
            }

            // [0] - touch events file descriptor
            // [1] - wakeup pipe for userland application threads
            // 注意：这个数组每轮都会重建，所以"摘掉触摸 fd"不能只改本轮——
            // 必须靠 `touch_alive` 记住状态，否则会每轮重复进错误分支刷日志
            // （实测刷了 3000+ 行、把 /var 的 64MB tmpfs 写满）。
            let mut file_descriptors = [
                libc::pollfd {
                    fd: if touch_alive { touch_input.fd() } else { -1 },
                    events: if touch_alive { libc::POLLIN } else { 0 },
                    revents: 0,
                },
                libc::pollfd {
                    fd: wakeup_read_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];

            // Block until an fd has activity or the timeout expires.
            // Retry on EINTR, bail on any other error.
            // SAFETY: fds is a valid 2-element array while poll runs.
            let poll_result = unsafe {
                libc::poll(
                    file_descriptors.as_mut_ptr(),
                    file_descriptors.len() as libc::nfds_t,
                    timeout_ms,
                )
            };
            if poll_result < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(PlatformError::Other(format!("poll failed: {err}")));
            }

            let err_bits = libc::POLLERR | libc::POLLHUP | libc::POLLNVAL;
            // 触摸设备消失（uinput 注入器退出、或热插拔）不该把整个 app 带走：
            // 把死掉的 fd 从 poll 集合里摘掉，只保留 wakeup 管道继续跑。
            // 真机上触摸节点不会消失，但在模拟器里注入器一退出就 HUP，
            // 之前这里直接 Err → 进程退出，看起来像"app 自己崩了"。
            if file_descriptors[0].revents & err_bits != 0 {
                log::warn!(
                    "touch fd died (revents={:#x})，摘掉它并尝试重新打开触摸设备",
                    file_descriptors[0].revents
                );
                file_descriptors[0].fd = -1;
                file_descriptors[0].events = 0;
                file_descriptors[0].revents = 0;
                touch_alive = false;
                touch_retry_at = Some(Instant::now() + TOUCH_REOPEN_AFTER);
            }
            if file_descriptors[1].revents & err_bits != 0 {
                return Err(PlatformError::Other(format!(
                    "poll: wakeup fd died (revents={:#x})",
                    file_descriptors[1].revents
                )));
            }

            // Empty the pipe before running closures so any new wakeup that arrives
            // while a closure runs still triggers another loop iteration.
            if file_descriptors[1].revents & libc::POLLIN != 0 {
                wakeup::drain(&self.wakeup.read);
                let pending: Vec<_> = self
                    .queue
                    .lock()
                    .expect("event loop closure queue poisoned")
                    .drain(..)
                    .collect();
                for c in pending {
                    c();
                }
            }

            // Check early for quit before doing more work
            if self.quit_flag.load(Ordering::SeqCst) {
                break;
            }

            // Touch activity counts as user interaction, so it resets the
            // suspend countdown
            if touch_alive && file_descriptors[0].revents & libc::POLLIN != 0 {
                last_interaction = Instant::now();
            }

            if touch_alive {
                touch_input.poll(&self.window, applied_rotation);
            }
            slint::platform::update_timers_and_animations();

            let black_and_white = self.black_and_white.load(Ordering::Relaxed);

            let app_rotation = self.rotation.load(Ordering::Relaxed);
            let rotation_changed = app_rotation != applied_rotation;
            if rotation_changed {
                applied_rotation = app_rotation;
                self.window.set_size(window_size(app_rotation));
                self.window.request_redraw();
            }
            self.window.draw_if_needed(|renderer| {
                renderer.set_rendering_rotation(match add_launch_offset(applied_rotation) {
                    90 => RenderingRotation::Rotate90,
                    180 => RenderingRotation::Rotate180,
                    270 => RenderingRotation::Rotate270,
                    _ => RenderingRotation::NoRotation,
                });
                let full_repaint = rotation_changed || crate::take_full_repaint_request();
                if full_repaint {
                    // 清空 partial renderer 缓存：本帧按整窗重新绘制，渲染完再切回增量。
                    renderer.set_repaint_buffer_type(RepaintBufferType::NewBuffer);
                }
                let render_t0 = std::time::Instant::now();
                let dirty = renderer.render(&mut rgb_buffer, width);
                if full_repaint {
                    renderer.set_repaint_buffer_type(RepaintBufferType::ReusedBuffer);
                }
                let origin = dirty.bounding_box_origin();
                let size = dirty.bounding_box_size();
                let (x0, y0) = (origin.x as usize, origin.y as usize);
                let (w, h) = (size.width as usize, size.height as usize);

                // 只把 PartialRenderer 真正重绘过的脏子矩形逐行写入 fb0。
                // 不能按外接 bounding_box 整块拷 rgb_buffer：Slint 只画脏子矩形，
                // 外接矩形内部的缝隙不会重画，整块拷会把旧像素盖回屏幕空白区。
                let screen_h = frame_buffer.height as usize;
                let mut mid_gray: usize = 0;
                let mut dirty_area: usize = 0;
                for (so, ss) in dirty.iter() {
                    let sx0 = (so.x.max(0) as usize).min(width);
                    let sy0 = (so.y.max(0) as usize).min(screen_h);
                    let sx1 = (so.x.max(0) as usize + ss.width.max(0) as usize).min(width);
                    let sy1 = (so.y.max(0) as usize + ss.height.max(0) as usize).min(screen_h);
                    if sx1 <= sx0 || sy1 <= sy0 {
                        continue;
                    }
                    dirty_area += (sx1 - sx0) * (sy1 - sy0);
                    for y in sy0..sy1 {
                        let start = y * width + sx0;
                        for p in &rgb_buffer[start..start + (sx1 - sx0)] {
                            let raw =
                                ((77 * p.r as u32 + 150 * p.g as u32 + 29 * p.b as u32) >> 8) as u8;
                            let value = if raw >= 248 {
                                255
                            } else if raw <= 24 {
                                0
                            } else {
                                raw
                            };
                            if (24..=232).contains(&value) {
                                mid_gray += 1;
                            }
                        }
                    }
                }
                let gray_ratio = if dirty_area > 0 {
                    mid_gray as f32 / dirty_area as f32
                } else {
                    0.0
                };
                let use_du = framebuffer::want_du(gray_ratio);
                let threshold = black_and_white || use_du;
                let gray = &mut gray_buffer[..width];
                for (so, ss) in dirty.iter() {
                    let sx0 = (so.x.max(0) as usize).min(width);
                    let sy0 = (so.y.max(0) as usize).min(screen_h);
                    let sx1 = (so.x.max(0) as usize + ss.width.max(0) as usize).min(width);
                    let sy1 = (so.y.max(0) as usize + ss.height.max(0) as usize).min(screen_h);
                    if sx1 <= sx0 || sy1 <= sy0 {
                        continue;
                    }
                    let sw = sx1 - sx0;
                    for y in sy0..sy1 {
                        let start = y * width + sx0;
                        for (g, p) in gray[..sw].iter_mut().zip(rgb_buffer[start..start + sw].iter()) {
                            let raw =
                                ((77 * p.r as u32 + 150 * p.g as u32 + 29 * p.b as u32) >> 8) as u8;
                            let value = if raw >= 248 {
                                255
                            } else if raw <= 24 {
                                0
                            } else {
                                raw
                            };
                            *g = if threshold {
                                if value < 128 { 0x00 } else { 0xff }
                            } else {
                                value
                            };
                        }

                        frame_buffer.write_line(y, sx0..sx1, &gray[..sw]);
                    }
                }

                // A rotation change rewrites every pixel so we refresh the whole panel
                // so no ghost of the old orientation survives. 同理，"每 N 页整屏
                // 刷一次"的策略也是**画完这一帧**再整屏刷（`request_full_refresh`）。
                let full = crate::take_full_refresh_request();
                if std::env::var_os("KINDLE_FB_DEBUG").is_some() {
                    eprintln!(
                        "[{}] [fb] render#{} dirty=({},{} {}x{}) {} {:.0}ms",
                        hms_ms(),
                        FRAME.fetch_add(1, Ordering::Relaxed) + 1,
                        x0,
                        y0,
                        w,
                        h,
                        if full { "FULL(GC16)" } else { "partial" },
                        render_t0.elapsed().as_secs_f64() * 1000.0
                    );
                }
                let t_refresh = std::time::Instant::now();
                if rotation_changed || full {
                    // 整屏 GC16 一定会看到"黑闪"，所以每次都记一行（不靠调试开关）：
                    // 真机反馈"翻页还是闪黑"时，run.log 里这行能直接定位是谁触发的。
                    eprintln!(
                        "[{}] [fb] 整屏 GC16 刷新 · 原因={}",
                        hms(),
                        if rotation_changed { "旋转" } else { "request_full_refresh" }
                    );
                    frame_buffer.refresh_full();
                } else {
                    frame_buffer.refresh_region(origin, size, gray_ratio, use_du);
                }
                if std::env::var_os("KINDLE_FB_DEBUG").is_some() {
                    eprintln!(
                        "[{}] [fb] refresh took {:.0}ms",
                        hms_ms(),
                        t_refresh.elapsed().as_secs_f64() * 1000.0
                    );
                }
            });
        }

        Ok(())
    }
}

fn duration_to_ms(d: Duration) -> libc::c_int {
    // Round up to at least 1 ms. A timeout of 0 makes poll skip the wait
    // entirely, which would spin the CPU if a tiny timer kept re-firing.
    d.as_millis().clamp(1, libc::c_int::MAX as u128) as libc::c_int
}

/// Devices with an accelerometer let the framework flip its UI 180° when
/// held the other way up. Touch input then already arrives flipped, but the
/// framebuffer does not, so rendering has to compensate by whatever the
/// framework thinks is up when the app starts. 
fn launch_render_offset() -> u32 {
    let flipped = has_accelerometer()
        && std::process::Command::new("lipc-get-prop")
            .args(["com.lab126.winmgr", "accelerometer"])
            .output()
            .is_ok_and(|out| out.status.success() && out.stdout.trim_ascii() == b"D");
    if flipped { 180 } else { 0 }
}

/// 本地时间 `HH:MM:SS`（`run.log` 逐行时间戳；和 `weread_kindle::clock::local_hms` 同格式）。
/// `HH:MM:SS.mmm`（调试用，毫秒精度，便于把「触摸 → 渲染」串起来算耗时）。
pub(crate) fn hms_ms() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    format!("{}.{:03}", hms(), now.subsec_millis())
}

pub(crate) fn hms() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as libc::time_t)
        .unwrap_or(0);
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ok = unsafe { !libc::localtime_r(&secs, &mut tm).is_null() };
    if ok {
        format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
    } else {
        String::new()
    }
}

/// `CLOCK_BOOTTIME`（单调时钟，**含 suspend-to-RAM 的时间**）。
/// 失败返回 None（调用方退回 `Instant`）。
fn boottime() -> Option<Duration> {
    let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
    // CLOCK_BOOTTIME = 7（Linux）
    let rc = unsafe { libc::clock_gettime(7, &mut ts) };
    if rc != 0 || ts.tv_sec < 0 {
        return None;
    }
    Some(Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32))
}
