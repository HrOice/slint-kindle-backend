use slint::LogicalPosition;
use slint::platform::software_renderer::MinimalSoftwareWindow;
use slint::platform::{PointerEventButton, WindowEvent};

// Touchscreen driver event. Layout has to match exactly what the kernel writes.
#[repr(C)]
struct TouchInputEvent {
    timestamp_seconds: u32,
    timestamp_microseconds: u32,
    kind: u16,
    code: u16,
    value: i32,
}

// Kernel-defined IDs we match against the `kind` and `code` fields of each event.
const EVENT_SYNC: u16 = 0;
const EVENT_ABSOLUTE_AXIS: u16 = 3;
const SYNC_REPORT: u16 = 0;
const SINGLE_TOUCH_POSITION_X: u16 = 0x00;
const PRESSURE_AXIS: u16 = 0x18;
const TOUCH_SLOT: u16 = 0x2f;
const TOUCH_POSITION_X: u16 = 0x35;
const TOUCH_POSITION_Y: u16 = 0x36;
const TOUCH_TRACKING_ID: u16 = 0x39;

// The following constants/functions replicate Linux kernel C macros from <linux/input.h>
// that aren't exposed by the `libc` crate. The formulas expand the _IOW/_IOR macro:
//   _IOC(dir, type, nr, size) = (dir << 30) | (size << 16) | (type << 8) | nr

// EVIOCGRAB: exclusively grabs an input device so no other process receives
// its events. This is essential on Kindle Touch because the zforce touch controller
// is initialized by the framework/X — if we stop the framework, zforce disconnects
// and becomes unusable. Instead, we keep the framework running and grab the device.
// C macro: #define EVIOCGRAB _IOW('E', 0x90, int)
const EVIOCGRAB: libc::c_ulong = 0x40044590;

// C macro: #define EVIOCGABS(abs) _IOR('E', 0x40 + (abs), struct input_absinfo)
// struct input_absinfo is 6 × i32 = 24 bytes
fn eviocgabs(axis: u8) -> libc::c_ulong {
    (2 << 30) | (24 << 16) | ((b'E' as libc::c_ulong) << 8) | (0x40 + axis as libc::c_ulong)
}

/// Kernel struct returned by EVIOCGABS.
#[repr(C)]
#[derive(Default)]
struct InputAbsinfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

pub(crate) struct TouchInput {
    file_descriptor: libc::c_int,
    // Protocol-B slot that the incoming ABS_MT_* events currently describe. The
    // driver only emits ABS_MT_SLOT once a second finger appears, so the first
    // contact is implicitly slot 0.
    active_slot: i32,
    // The slot we treat as "the pointer". Slint has no concept of more than one
    // pointer, so we lock onto the first finger down and ignore the others until
    // it lifts. Without this, a second finger's coordinates land in the same
    // x/y and the pointer jitters back and forth between the two fingers.
    tracked_slot: Option<i32>,
    x: f32,
    y: f32,
    pressed: bool,
    screen_width: f32,
    screen_height: f32,
    /// Rotation the panel is currently drawn with, handed over on each poll.
    rotation: u32,
    /// Maximum raw X value reported by the touch controller (from EVIOCGABS).
    max_x: f32,
    /// Maximum raw Y value reported by the touch controller (from EVIOCGABS).
    max_y: f32,
    /// 按下点（逻辑坐标），用于判断这次是点击还是滑动。
    press_x: f32,
    press_y: f32,
    /// 本次按压是否已经被判定成滑动手势（判定后不再发 Released）。
    swipe: Option<crate::Swipe>,
    /// 按下时刻，用来判长按（`LONG_PRESS_MS`）。
    press_at: Option<std::time::Instant>,
    /// 这次按压已经报过长按（报完就不再当点击）。
    long_fired: bool,
    /// 已经报到第几档（0 = 还没报过）。
    long_tier: u8,
}

/// 长按的三档时刻（毫秒）→ 选区粒度（1 字/词、2 半句、3 整句）。
/// 按住不放会依次收到三档，应用层逐级扩大选区。
pub(crate) const LONG_PRESS_TIERS: [(u64, u8); 3] = [(500, 1), (1000, 2), (1500, 3)];
/// 长按允许的抖动（逻辑像素）：超过它就算"在滑动"，不报长按。
pub(crate) const LONG_PRESS_SLOP: f32 = 48.0;

/// 触摸是否被禁用（锁屏时置 false）。全局开关，锁屏/解锁各翻一次。
static TOUCH_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(true);

pub(crate) fn set_enabled(on: bool) {
    TOUCH_ENABLED.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn touch_enabled() -> bool {
    TOUCH_ENABLED.load(std::sync::atomic::Ordering::Relaxed)
}

/// 位移超过这个值就算"滑动"，而不是点击。
const SWIPE_THRESHOLD: f32 = 140.0;

/// 判手势：横竖哪个方向位移大就是哪个方向，阈值 140px。
///
/// 只认单向的主要原因不是"看不清"，而是**不能把点击误判成滑动**：
/// 墨水屏上手指按下常常带十几像素的抖动，阈值太小会到处翻页。
pub(crate) fn classify_gesture(dx: f32, dy: f32, x: f32, y: f32) -> Option<crate::Swipe> {
    if dx.abs() < SWIPE_THRESHOLD && dy.abs() < SWIPE_THRESHOLD {
        return None;
    }
    let horizontal = dx.abs() >= dy.abs();
    Some(crate::Swipe {
        dx: dx as i32,
        dy: dy as i32,
        x: x as i32,
        y: y as i32,
        horizontal,
    })
}

impl TouchInput {
    pub(crate) fn open(screen_width: u32, screen_height: u32) -> std::io::Result<Self> {
        Self::open_with(screen_width, screen_height, true)
    }

    /// 重新打开：**不用** `KINDLE_TOUCH_DEVICE` 那个（注入器退出后节点就没了），
    /// 直接找面板自己的触摸设备。
    pub(crate) fn reopen(screen_width: u32, screen_height: u32) -> std::io::Result<Self> {
        Self::open_with(screen_width, screen_height, false)
    }

    fn open_with(
        screen_width: u32,
        screen_height: u32,
        allow_env: bool,
    ) -> std::io::Result<Self> {
        // An explicit device wins, so a uinput test device can stand in for
        // the panel's controller (e.g. when verifying gestures in an emulator).
        let path = match if allow_env {
            std::env::var("KINDLE_TOUCH_DEVICE")
        } else {
            Err(std::env::VarError::NotPresent)
        } {
            Ok(p) if !p.is_empty() => {
                log::info!("using touch device from KINDLE_TOUCH_DEVICE: {p}");
                p
            }
            _ => Self::find_touch_device().ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "no touch input device found (looked for ABS_MT_POSITION_X in /dev/input/event*)",
                )
            })?,
        };
        let c_path = std::ffi::CString::new(path).unwrap();
        let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }

        // Exclusively grab the device so X/framework doesn't consume our events.
        //
        // 抢不到也不要致命退出：模拟器/某些真机上框架（lab126_gui、powerd）
        // 会先抓住设备，此时我们仍然能读到事件（只是框架也会收到一份）。
        // 之前这里直接 return Err，导致"新虚拟机上界面一片空白"——实际是
        // 进程在 open 触摸这一步就退出了。
        let ret = unsafe { libc::ioctl(fd, EVIOCGRAB as _, 1 as libc::c_int) };
        if ret < 0 {
            log::warn!(
                "could not grab touch device ({})，继续只读监听（事件可能被框架同时消费）",
                std::io::Error::last_os_error()
            );
        }

        // Query the axis ranges from the device so we scale correctly. On
        // failure we fall back to a common 12-bit max, but log it: a wrong range
        // silently maps touches to the wrong coordinates, which is otherwise
        // baffling to diagnose.
        let max_x = Self::query_axis_max(fd, TOUCH_POSITION_X as u8).unwrap_or_else(|| {
            log::warn!(
                "could not read touch X axis range; assuming max 4095, touch may be miscalibrated"
            );
            4095
        }) as f32;
        let max_y = Self::query_axis_max(fd, TOUCH_POSITION_Y as u8).unwrap_or_else(|| {
            log::warn!(
                "could not read touch Y axis range; assuming max 4095, touch may be miscalibrated"
            );
            4095
        }) as f32;

        Ok(Self {
            file_descriptor: fd,
            active_slot: 0,
            tracked_slot: None,
            x: 0.0,
            y: 0.0,
            pressed: false,
            screen_width: screen_width as f32,
            screen_height: screen_height as f32,
            rotation: 0,
            max_x,
            max_y,
            press_x: 0.0,
            press_y: 0.0,
            swipe: None,
            press_at: None,
            long_fired: false,
            long_tier: 0,
        })
    }

    /// Query the maximum value for an absolute axis via EVIOCGABS.
    fn query_axis_max(fd: libc::c_int, axis: u8) -> Option<i32> {
        let mut info = InputAbsinfo::default();
        let ret = unsafe { libc::ioctl(fd, eviocgabs(axis) as _, &mut info as *mut InputAbsinfo) };
        // A non-positive maximum would make the scale factor divide by zero
        // (producing inf/NaN coordinates), so treat it as "unknown" and let the
        // caller fall back to a sane default.
        if ret < 0 || info.maximum <= 0 {
            None
        } else {
            Some(info.maximum)
        }
    }

    /// Scan /dev/input/event* for a device that reports ABS_MT_POSITION_X (0x35).
    fn find_touch_device() -> Option<String> {
        for n in 0..10 {
            let path = format!("/dev/input/event{n}");
            let c_path = std::ffi::CString::new(path.as_str()).unwrap();
            let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK) };
            if fd < 0 {
                continue;
            }
            // EVIOCGBIT(EV_ABS, size) = _IOC(_IOC_READ, 'E', 0x20 + EV_ABS, size)
            // For ABS (0x03): ioctl number is 0x80404520 + 0x03 = we compute it manually.
            // We need at least 8 bytes to cover bit 0x35 (byte index 6, bit 5).
            let mut abs_bits = [0u8; 8];
            // EVIOCGBIT(EV_ABS=3, 8) on 32-bit: _IOC(2, 'E', 0x23, 8)
            let request: libc::c_ulong = 2 << 30 | 8 << 16 | (b'E' as libc::c_ulong) << 8 | 0x23;
            let ret = unsafe { libc::ioctl(fd, request as _, abs_bits.as_mut_ptr()) };
            unsafe { libc::close(fd) };
            if ret < 0 {
                continue;
            }
            // Check bit 0x35 (ABS_MT_POSITION_X): byte 0x35/8 = 6, bit 0x35%8 = 5
            if abs_bits[6] & (1 << 5) != 0 {
                return Some(path);
            }
        }
        None
    }

    /// Raw fd of the touch device, for use with `poll(2)` in the event loop.
    /// 没有可用触摸设备时的占位实现：`fd()` 是 -1，调用方（poll）用
    /// `touch_alive == false` 跳过它，界面照样画，只是点不动。
    pub(crate) fn none() -> Self {
        Self {
            file_descriptor: -1,
            active_slot: 0,
            tracked_slot: None,
            x: 0.0,
            y: 0.0,
            pressed: false,
            screen_width: 0.0,
            screen_height: 0.0,
            rotation: 0,
            max_x: 0.0,
            max_y: 0.0,
            press_x: 0.0,
            press_y: 0.0,
            swipe: None,
            press_at: None,
            long_fired: false,
            long_tier: 0,
        }
    }

    pub(crate) fn fd(&self) -> libc::c_int {
        self.file_descriptor
    }

    /// 平台 poll 超时：手指按着、还没判成长按/滑动时，最多等 50ms 就要回来
    /// 检查长按（否则 poll 会一直睡到下一个事件，长按永远不触发）。
    pub(crate) fn next_timeout(&self) -> Option<std::time::Duration> {
        if self.pressed && self.long_tier < 3 && self.swipe.is_none() && self.press_at.is_some() {
            Some(std::time::Duration::from_millis(50))
        } else {
            None
        }
    }

    /// Read any waiting touch events and forward them to the window as pointer events.
    pub(crate) fn poll(&mut self, window: &MinimalSoftwareWindow, rotation: u32) {
        self.rotation = rotation;
        // 锁屏：事件照样从 fd 里读走（不然内核缓冲堆满就再也收不到按键
        // 之外的任何东西），但一个都不交给 Slint。
        if !touch_enabled() {
            if self.pressed {
                self.pressed = false;
                self.swipe = None;
                window.dispatch_event(slint::platform::WindowEvent::PointerExited);
            }
            while self.read_event().is_some() {}
            return;
        }
        // **先把内核里已经排队的事件读干净，再判长按。**
        //
        // 以前先算 elapsed 再 read_event：Slint 重绘一帧（全屏/浮层切换）
        // 在 PW3 上要几百毫秒，用户点「返回」时按下+抬起都在 fd 队列里，等
        // 主循环回来时 elapsed 已 >= 500ms，于是普通点击被误判成长按（发
        // PointerExited 取消 click）——真机上表现为「评论页点返回没反应」。
        // 现在读到抬指会把 pressed 清掉，长按自然不会误报。
        while let Some(event) = self.read_event() {
            match (event.kind, event.code) {
                (EVENT_ABSOLUTE_AXIS, TOUCH_SLOT) => {
                    self.active_slot = event.value;
                }
                (EVENT_ABSOLUTE_AXIS, TOUCH_POSITION_X) if self.is_tracked_slot() => {
                    self.x = (event.value as f32) * self.screen_width / self.max_x;
                }
                (EVENT_ABSOLUTE_AXIS, TOUCH_POSITION_Y) if self.is_tracked_slot() => {
                    self.y = (event.value as f32) * self.screen_height / self.max_y;
                }
                (EVENT_ABSOLUTE_AXIS, TOUCH_TRACKING_ID) => {
                    if event.value == -1 {
                        // The finger in the active slot lifted. Only end the
                        // stroke if it was the one we were following; a lifted
                        // secondary finger must not release the pointer.
                        if self.tracked_slot == Some(self.active_slot) {
                            self.tracked_slot = None;
                            self.release(window);
                        }
                    } else if self.tracked_slot.is_none() {
                        // First finger down owns the pointer until it lifts.
                        self.tracked_slot = Some(self.active_slot);
                    }
                }
                (EVENT_SYNC, SYNC_REPORT) => self.commit(window),
                _ => {}
            }
        }
        // 长按：手指还按着、没动过（没判成滑动）→ 按按住时长逐级报档
        // （500ms 字/词、1000ms 半句、1500ms 整句）。平台循环在按着时会带
        // 50ms 超时醒来，所以这里不用定时器。
        // 第一次触发时就把这次按压"取消"掉（发 PointerExited，Slint 不会
        // 再发 click）；后续档位只加报事件、不再重复发 PointerExited。
        if self.pressed && self.swipe.is_none() {
            if let Some(at) = self.press_at {
                let elapsed = at.elapsed().as_millis() as u64;
                let mut fired = 0u8;
                for (ms, tier) in LONG_PRESS_TIERS {
                    if elapsed >= ms && tier > self.long_tier {
                        fired = tier;
                    }
                }
                if fired > 0 {
                    self.long_tier = fired;
                    let (x, y) = (self.press_x, self.press_y);
                    if !self.long_fired {
                        self.long_fired = true;
                        let _ = window.dispatch_event_with_result(WindowEvent::PointerExited);
                    }
                    crate::fire_long_press(crate::LongPress {
                        x: x as i32,
                        y: y as i32,
                        tier: fired,
                    });
                }
            }
        }
    }

    fn read_event(&self) -> Option<TouchInputEvent> {
        let mut event = TouchInputEvent {
            timestamp_seconds: 0,
            timestamp_microseconds: 0,
            kind: 0,
            code: 0,
            value: 0,
        };
        let bytes_read = unsafe {
            libc::read(
                self.file_descriptor,
                &mut event as *mut TouchInputEvent as *mut libc::c_void,
                std::mem::size_of::<TouchInputEvent>(),
            )
        };
        (bytes_read > 0).then_some(event)
    }

    fn release(&mut self, window: &MinimalSoftwareWindow) {
        if !self.pressed {
            self.press_at = None;
            self.long_fired = false;
            self.long_tier = 0;
            return;
        }
        self.pressed = false;
        let held = self
            .press_at
            .map(|at| at.elapsed().as_millis())
            .unwrap_or(0);
        self.press_at = None;
        if std::env::var_os("KINDLE_FB_DEBUG").is_some() {
            eprintln!(
                "[{}] [touch] release held={}ms long_fired={} swipe={}",
                crate::platform::hms_ms(),
                held,
                self.long_fired,
                self.swipe.is_some()
            );
        }
        if self.long_fired {
            // 长按过：这次按压不是点击（PointerExited 早在第一次触发时发过了）。
            self.long_fired = false;
            self.long_tier = 0;
            self.swipe = None;
            return;
        }
        match self.swipe.take() {
            // 手势：把这次按压**取消**掉（Slint 收到 Exited 会 pressed=false 并
            // 放弃 click），然后把方向交给应用层。
            Some(sw) => {
                let _ = window.dispatch_event_with_result(WindowEvent::PointerExited);
                crate::fire_swipe(sw);
            }
            None => {
                let _ = window.dispatch_event_with_result(WindowEvent::PointerReleased {
                    position: self.logical_position(),
                    button: PointerEventButton::Left,
                });
                // 普通点击（不是滑动/长按）：交给应用层的全局点击回调
                // （先让 Slint 处理完 clicked，再通知，状态已是最新的）。
                crate::fire_tap(crate::Tap {
                    x: self.press_x as i32,
                    y: self.press_y as i32,
                });
            }
        }
    }

    /// Whether the slot the driver is currently describing is the one we follow.
    fn is_tracked_slot(&self) -> bool {
        self.tracked_slot == Some(self.active_slot)
    }

    // Called when the driver signals batch of events is finished. Dispatch
    // a press if the finger just touched down, or a move if it was already down.
    fn commit(&mut self, window: &MinimalSoftwareWindow) {
        if self.tracked_slot.is_none() {
            return;
        }
        // 长按已经报过：不再把 pointer 事件塞给 Slint（否则松手会当成点击）。
        if self.long_fired {
            return;
        }
        let position = self.logical_position();
        let pointer_event = if self.pressed {
            // 还在按着：顺便判断位移够不够成手势（只判一次，判完就一直算手势）。
            if self.swipe.is_none() {
                let dx = position.x - self.press_x;
                let dy = position.y - self.press_y;
                self.swipe = classify_gesture(dx, dy, self.press_x, self.press_y);
                if self.swipe.is_none()
                    && (dx.abs() > LONG_PRESS_SLOP || dy.abs() > LONG_PRESS_SLOP)
                {
                    // 动了但还不够滑动阈值：这次按压不再是"按住不动"，
                    // 长按不再触发（否则拖到一半松手会弹选区）。
                    self.press_at = None;
                }
            }
            WindowEvent::PointerMoved { position }
        } else {
            self.pressed = true;
            self.press_x = position.x;
            self.press_y = position.y;
            self.swipe = None;
            self.press_at = Some(std::time::Instant::now());
            self.long_fired = false;
            self.long_tier = 0;
            WindowEvent::PointerPressed {
                position,
                button: PointerEventButton::Left,
            }
        };
        let _ = window.dispatch_event_with_result(pointer_event);
    }

    /// Only the app's rotation is undone, not the launch offset: when the
    /// framework has flipped the display it already flips touch but not pixels.
    fn logical_position(&self) -> LogicalPosition {
        let (x, y) = undo_rotation(
            self.x,
            self.y,
            self.screen_width,
            self.screen_height,
            self.rotation,
        );
        LogicalPosition::new(x, y)
    }
}

impl Drop for TouchInput {
    fn drop(&mut self) {
        // Release the exclusive grab before closing
        unsafe { libc::ioctl(self.file_descriptor, EVIOCGRAB as _, 0 as libc::c_int) };
        unsafe { libc::close(self.file_descriptor) };
    }
}

pub(crate) fn has_accelerometer() -> bool {
    std::fs::read_to_string("/proc/bus/input/devices")
        .is_ok_and(|devices| lists_accelerometer(&devices))
}

fn lists_accelerometer(proc_devices: &str) -> bool {
    proc_devices
        .lines()
        .filter_map(|line| line.strip_prefix("B: ABS="))
        .any(|hex_words| {
            let axes = hex_words.split_whitespace().fold(0u64, |axes, word| {
                axes << 32 | u64::from_str_radix(word, 16).unwrap_or(0)
            });
            let reports = |axis: u16| axes & (1 << axis) != 0;
            reports(PRESSURE_AXIS)
                && !reports(SINGLE_TOUCH_POSITION_X)
                && !reports(TOUCH_POSITION_X)
        })
}

/// Slint rotates pixels on the way out but expects pointer events in the
/// un-rotated logical frame, and it exposes no inverse of its rotation, so
/// the mapping from panel pixel back to the app's frame has to live here.
fn undo_rotation(x: f32, y: f32, panel_width: f32, panel_height: f32, rotation: u32) -> (f32, f32) {
    match rotation {
        90 => (y, panel_width - x),
        180 => (panel_width - x, panel_height - y),
        270 => (panel_height - y, x),
        _ => (x, y),
    }
}

#[cfg(test)]
mod tests {
    use super::{lists_accelerometer, undo_rotation};

    #[test]
    fn undo_rotation_inverts_slints_rendering_rotation() {
        // Inputs are where Slint's clockwise RenderingRotation puts app pixel
        // (100, 300) on a portrait 1072x1448 panel.
        let (panel_width, panel_height) = (1072.0, 1448.0);
        assert_eq!(
            undo_rotation(100.0, 300.0, panel_width, panel_height, 0),
            (100.0, 300.0)
        );
        assert_eq!(
            undo_rotation(panel_width - 300.0, 100.0, panel_width, panel_height, 90),
            (100.0, 300.0)
        );
        assert_eq!(
            undo_rotation(
                panel_width - 100.0,
                panel_height - 300.0,
                panel_width,
                panel_height,
                180
            ),
            (100.0, 300.0)
        );
        assert_eq!(
            undo_rotation(300.0, panel_height - 100.0, panel_width, panel_height, 270),
            (100.0, 300.0)
        );
    }

    #[test]
    fn accelerometer_is_a_pressure_only_device() {
        assert!(lists_accelerometer("B: ABS=1000000\n"));
        // Touchscreen: pressure plus multitouch positions.
        assert!(!lists_accelerometer("B: ABS=260000 1000000\n"));
        // Pen: pressure plus x/y.
        assert!(!lists_accelerometer("B: ABS=1000003\n"));
    }
}
