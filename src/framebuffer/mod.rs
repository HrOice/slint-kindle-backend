mod ffi;

use std::cell::Cell;
use std::ops::Range;
use std::os::fd::AsRawFd;

use ffi::{
    FBIOGET_FSCREENINFO, FBIOGET_VSCREENINFO, FbFixScreeninfo, FbVarScreeninfo, MXCFB_SEND_UPDATE,
    MXCFB_SEND_UPDATE_MTK, MXCFB_SEND_UPDATE_REX, MXCFB_SEND_UPDATE_ZELDA,
    MXCFB_WAIT_FOR_UPDATE_COMPLETE, MXCFB_WAIT_FOR_UPDATE_SUBMISSION, TEMP_USE_AMBIENT,
    UPDATE_MODE_FULL, UPDATE_MODE_PARTIAL, UpdateMarkerData, UpdateRect, UpdateRequest,
    UpdateRequestMtk, UpdateRequestRex, UpdateRequestZelda, EPDC_FLAG_FORCE_MONOCHROME,
    WAVEFORM_MODE_A2, WAVEFORM_MODE_AUTO, WAVEFORM_MODE_DU, WAVEFORM_MODE_GC16,
    WAVEFORM_MODE_GC16_FAST, WAVEFORM_MODE_GL16, WAVEFORM_MODE_GL16_FAST, WAVEFORM_MODE_REAGL,
};

/// 一次提交的结果：成功 / 暂时失败（忙，波形还能用）/ 内核不认这个波形。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Submit {
    Ok,
    Transient,
    Unsupported,
}

/// Which MXCFB update ioctl this kernel accepts, varies with the Kindle model
///
//We probe on first refresh and remember the winner instead of retrying the failing ioctl every frame.
#[derive(Clone, Copy)]
enum UpdateVariant {
    /// `MXCFB_SEND_UPDATE` — 72-byte struct, older devices.
    Legacy,
    /// `MXCFB_SEND_UPDATE_REX` — 80-byte struct, Paperwhite 10th gen and newer.
    Rex,
    /// `MXCFB_SEND_UPDATE_ZELDA` — 88-byte struct, KOA2/KOA3 (Oasis 2/3).
    Zelda,
    /// `MXCFB_SEND_UPDATE_MTK` — 96-byte struct, MediaTek devices (Basic 2022,
    /// Paperwhite 5, Scribe).
    Mtk,
    /// No variant was accepted. Cached so a hopeless kernel costs one probe
    /// and one error log total, not three failing ioctls per frame.
    Unsupported,
}

impl UpdateVariant {
    /// Probed oldest ABI first.
    const PROBE_ORDER: [UpdateVariant; 4] = [Self::Legacy, Self::Rex, Self::Zelda, Self::Mtk];
}

/// Memory-mapped handle to the Kindle's e-ink framebuffer.
///
/// Pixel format is 8-bit grayscale (one byte per pixel). The `stride` may be
/// wider than `width` due to hardware alignment requirements.
pub(crate) struct Framebuffer {
    file: std::fs::File,
    map: *mut u8,
    len: usize,
    pub(crate) width: u32,
    pub(crate) height: u32,
    stride: usize,
    /// The update ioctl variant this kernel accepts, cached after the first
    /// successful refresh. `None` until then.
    update_variant: Cell<Option<UpdateVariant>>,
    /// 局部刷新能用的无闪波形探测结果。
    ///
    /// 真机反馈"屏幕变化还是闪一下，显示原来画面再切换到新页面"。原因是
    /// 之前常量写错了：`WAVEFORM_MODE_GL16` 写成了 3，而 Kindle 的 3 是
    /// `GC16_FAST`（medium fidelity，仍会闪）；真正的 GL16 是 5，原厂 Carta 屏
    /// 局部刷用 REAGL=8 且必须用 `UPDATE_MODE_FULL` 提交（只限制脏矩形，
    /// 不会整屏黑闪）。这里按 REAGL(FULL) → GL16(PARTIAL) → AUTO 依次降级。
    reagl_ok: Cell<bool>,
    gl16_ok: Cell<bool>,
    /// 下一个要用的 update_marker（递增，跳过 0）。
    next_marker_id: Cell<u32>,
    /// 最近一次成功提交的 marker（0 = 还没提交过）。
    last_marker: Cell<u32>,
    /// 已经等过完成的 marker（别重复等）。
    waited_marker: Cell<u32>,
}

/// 这一帧该不该用 2 级波形 DU。
///
/// 默认**不用 DU**：DU 是 2 级波形，必须先把抗锯齿字形阈值成纯黑/纯白，
/// 小字号文本边缘会被削成锯齿/毛刺（真机反馈"文本的毛刺很多"）。默认走
/// 16 级波形（GL16）保留字形灰阶抗锯齿，显示更平滑。
///
/// `gray_ratio` 仍保留用于日志统计/未来按内容策略；`WEREAD_FB_WAVE=du` 可
/// 显式切回 DU（或 `gl16`/`gl16fast`/`a2`/`reagl`/`auto` 指定其它波形）。
pub(crate) fn want_du(_gray_ratio: f32) -> bool {
    matches!(std::env::var("WEREAD_FB_WAVE").as_deref(), Ok("du"))
}

/// 2 级波形（DU/A2）要开 `EPDC_FLAG_FORCE_MONOCHROME`：驱动自己把区域量化成
/// 黑白（KOReader `refresh_k51` 对 DU 就是这么做的），否则灰像素会被模糊涂抹。
fn flags_for(waveform: u32) -> u32 {
    match waveform {
        WAVEFORM_MODE_DU | WAVEFORM_MODE_A2 => EPDC_FLAG_FORCE_MONOCHROME,
        _ => 0,
    }
}

/// `hist_bw_waveform_mode` / `hist_gray_waveform_mode`（旧 ABI 叫
/// `previous_bw_waveform_mode` / `previous_gray_waveform_mode`）。
/// 全屏 GC16 用 DU(黑白) + GC16(灰度)；局部 REAGL/GL16 两侧都填同一种波形。
fn hist_modes(waveform: u32) -> (u32, u32) {
    // 照抄 KOReader `framebuffer_mxcfb.lua::refresh_k51`：
    //   请求 REAGL  → 两个 hist 都是 REAGL（"REAGL all around"）
    //   请求 GC16   → hist_bw=DU, hist_gray=GC16
    //   其它        → hist_bw=DU, hist_gray=GC16_FAST
    if waveform == WAVEFORM_MODE_REAGL {
        (WAVEFORM_MODE_REAGL, WAVEFORM_MODE_REAGL)
    } else if waveform == WAVEFORM_MODE_GC16 {
        (WAVEFORM_MODE_DU, WAVEFORM_MODE_GC16)
    } else {
        (WAVEFORM_MODE_DU, WAVEFORM_MODE_GC16_FAST)
    }
}

// SAFETY: The mmap is process-wide and we only access it from the event loop thread.
unsafe impl Send for Framebuffer {}

impl Framebuffer {
    /// Open the framebuffer device and query its geometry from the kernel.
    ///
    /// This works on any Kindle model - the resolution and stride are read at
    /// runtime rather than being hardcoded.
    pub(crate) fn open() -> std::io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/fb0")?;

        let fd = file.as_raw_fd();

        let mut vinfo = FbVarScreeninfo::default();
        if unsafe {
            libc::ioctl(
                fd,
                FBIOGET_VSCREENINFO as _,
                &mut vinfo as *mut _ as *mut libc::c_void,
            )
        } == -1
        {
            return Err(std::io::Error::last_os_error());
        }

        let mut finfo = FbFixScreeninfo::default();
        if unsafe {
            libc::ioctl(
                fd,
                FBIOGET_FSCREENINFO as _,
                &mut finfo as *mut _ as *mut libc::c_void,
            )
        } == -1
        {
            return Err(std::io::Error::last_os_error());
        }

        let width = vinfo.xres;
        let height = vinfo.yres;
        let stride = finfo.line_length as usize;

        // The whole render path treats the mmap as one byte per pixel. A
        // different depth would silently produce garbled output, so reject it
        // with a clear error instead.
        if vinfo.bits_per_pixel != 8 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "unsupported framebuffer depth: {} bpp (expected 8-bit grayscale)",
                    vinfo.bits_per_pixel
                ),
            ));
        }

        if width == 0 || height == 0 || stride < width as usize {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid framebuffer geometry: {width}x{height}, stride={stride}"),
            ));
        }

        let len = stride * height as usize;

        let map = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };

        if map == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }

        Ok(Self {
            file,
            map: map as *mut u8,
            len,
            width,
            height,
            stride,
            update_variant: Cell::new(None),
            reagl_ok: Cell::new(true),
            gl16_ok: Cell::new(true),
            next_marker_id: Cell::new(1),
            last_marker: Cell::new(0),
            waited_marker: Cell::new(0),
        })
    }

    /// Write a horizontal span of grayscale pixels into the mmap at row `y`.
    pub(crate) fn write_line(&mut self, y: usize, x_range: Range<usize>, pixels: &[u8]) {
        let row_span = unsafe {
            std::slice::from_raw_parts_mut(
                self.map.add(y * self.stride + x_range.start),
                pixels.len(),
            )
        };
        row_span.copy_from_slice(pixels);
    }

    /// Fill the entire visible area with a single grayscale value (0x00 = black, 0xff = white).
    pub(crate) fn fill(&mut self, value: u8) {
        for y in 0..self.height as usize {
            let row = unsafe {
                std::slice::from_raw_parts_mut(self.map.add(y * self.stride), self.width as usize)
            };
            row.fill(value);
        }
    }

    /// 取下一个 marker（1..=u32::MAX，跳过 0；0 在内核里表示"没有"）。
    fn take_marker(&self) -> u32 {
        let m = self
            .next_marker_id
            .get()
            .checked_add(1)
            .unwrap_or(1)
            .max(1);
        self.next_marker_id.set(m);
        m
    }

    /// `MXCFB_WAIT_FOR_UPDATE_COMPLETE`：等某次更新画完。best-effort。
    fn wait_complete(&self, marker: u32) -> bool {
        if marker == 0 {
            return false;
        }
        let mut data = UpdateMarkerData {
            update_marker: marker,
            collision_test: 0,
        };
        // SAFETY: struct 合法且只活在这个调用里。
        let rv = unsafe {
            libc::ioctl(
                self.file.as_raw_fd(),
                MXCFB_WAIT_FOR_UPDATE_COMPLETE as _,
                &mut data as *mut _,
            )
        };
        rv != -1
    }

    /// `MXCFB_WAIT_FOR_UPDATE_SUBMISSION`：等某次更新被 EPDC 收下（还没画完）。
    fn wait_submission(&self, marker: u32) -> bool {
        if marker == 0 {
            return false;
        }
        let m = marker;
        // SAFETY: 内核就地读一个 u32 marker。
        let rv = unsafe {
            libc::ioctl(
                self.file.as_raw_fd(),
                MXCFB_WAIT_FOR_UPDATE_SUBMISSION as _,
                &m as *const u32,
            )
        };
        rv != -1
    }

    /// 提交一次更新，并按 KOReader（`framebuffer_mxcfb.lua::mxc_update`）的
    /// 次序做"栅栏"：
    ///
    /// * 发 REAGL / GC16 之前，先等**上一次**更新画完
    ///   （`wait_for_complete(prev)`）—— 不等的话两次更新会在 EPDC 里打架，
    ///   屏幕上就是"先闪一下旧画面、再切到新页面"；
    /// * 发 `UPDATE_MODE_FULL`（REAGL 必须 FULL）之后，再等**本次**更新画完，
    ///   并记住它（下次不用重复等）。
    ///
    /// 之所以要有这两步：我们以前永远用 `update_marker = 1` 且从不等完成，
    /// 翻页时新更新可能在上一次还在跑的时候就压进去，驱动只能丢掉/重排，
    /// 现象就是翻页闪一下。
    fn submit(&self, region: UpdateRect, waveform: u32, mode: u32) -> Submit {
        let prev = self.last_marker.get();
        if (waveform == WAVEFORM_MODE_REAGL || waveform == WAVEFORM_MODE_GC16)
            && prev != 0
            && prev != self.waited_marker.get()
        {
            if !self.wait_complete(prev) {
                self.wait_submission(prev);
            }
            self.waited_marker.set(prev);
        }
        let marker = self.take_marker();
        let mut res = match self.update_variant.get() {
            Some(variant) => self.send_update_variant(variant, region, waveform, mode, marker),
            None => {
                // 第一次：探出这个内核认哪个 ioctl 变体。**只有 EINVAL/ENOTTY 才
                // 说明"这个变体不对"**；EBUSY/EAGAIN 是"上一次还在跑"（epdc 队列满），
                // 等一下重试就行 —— 以前一律当成失败，会永久把变体/波形标成不可用。
                let mut chosen = None;
                let mut last_err = libc::EINVAL;
                for variant in UpdateVariant::PROBE_ORDER {
                    match self.send_update_variant(variant, region, waveform, mode, marker) {
                        Ok(()) => {
                            chosen = Some(variant);
                            break;
                        }
                        Err(e) => last_err = e,
                    }
                }
                self.update_variant
                    .set(Some(chosen.unwrap_or(UpdateVariant::Unsupported)));
                match chosen {
                    Some(_) => Ok(()),
                    None => Err(last_err),
                }
            }
        };
        // EBUSY/EAGAIN（驱动槽位满 / 撞上还没画完的一次）：等上一次画完再试一次。
        if let Err(e) = res {
            if e == libc::EBUSY || e == libc::EAGAIN {
                self.wait_complete(prev);
                res = match self.update_variant.get() {
                    Some(v) => self.send_update_variant(v, region, waveform, mode, marker),
                    None => Err(e),
                };
            }
        }
        if let Err(e) = res {
            eprintln!(
                "[{}] [fb] SEND_UPDATE 失败 errno={e}（波形={waveform} mode={mode} marker={marker}）",
                crate::platform::hms()
            );
            // 硬拒绝（这个波形/这个结构体内核不认）→ 调用方可以永久降级；
            // 其它（EBUSY/EAGAIN 重试后仍然失败）只是这一次没画上。
            return if matches!(e, libc::EINVAL | libc::ENOTTY) {
                Submit::Unsupported
            } else {
                Submit::Transient
            };
        }
        self.last_marker.set(marker);
        // FULL（含 REAGL）要等它画完：既保证下一次不打架，也顺带把波形
        // 完整跑完（否则后续的局部更新会跟它在屏上叠字）。
        if mode == UPDATE_MODE_FULL {
            if self.wait_complete(marker) {
                self.waited_marker.set(marker);
            } else {
                // 等失败也不能让 UI 狂刷（bible-kindle 同样睡 120ms 兜底）。
                std::thread::sleep(std::time::Duration::from_millis(120));
            }
        }
        Submit::Ok
    }

    /// Issue one specific update ioctl variant. Returns whether it succeeded.
    fn send_update_variant(
        &self,
        variant: UpdateVariant,
        region: UpdateRect,
        waveform: u32,
        mode: u32,
        marker: u32,
    ) -> Result<(), i32> {
        match variant {
            UpdateVariant::Legacy => self.send_update_legacy(region, waveform, mode, marker),
            UpdateVariant::Rex => self.send_update_rex(region, waveform, mode, marker),
            UpdateVariant::Zelda => self.send_update_zelda(region, waveform, mode, marker),
            UpdateVariant::Mtk => self.send_update_mtk(region, waveform, mode, marker),
            UpdateVariant::Unsupported => Err(libc::ENOTTY),
        }
    }

    /// Hand one of the `UpdateRequest*` structs to the kernel. Returns whether
    /// the ioctl succeeded.
    fn send_update_ioctl<T>(&self, request: libc::c_ulong, update: &T) -> Result<(), i32> {
        // SAFETY: `update` outlives the ioctl and matches the kernel's struct.
        let rv = unsafe { libc::ioctl(self.file.as_raw_fd(), request as _, update as *const _) };
        if rv == -1 {
            Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO))
        } else {
            Ok(())
        }
    }

    /// Issue the legacy `MXCFB_SEND_UPDATE` (72-byte struct). Returns whether the
    /// ioctl succeeded.
    fn send_update_legacy(
        &self,
        region: UpdateRect,
        waveform: u32,
        mode: u32,
        marker: u32,
    ) -> Result<(), i32> {
        let (hist_bw, hist_gray) = hist_modes(waveform);
        let update = UpdateRequest {
            update_region: region,
            waveform_mode: waveform,
            update_mode: mode,
            update_marker: marker,
            previous_bw_waveform_mode: hist_bw,
            previous_gray_waveform_mode: hist_gray,
            temperature: TEMP_USE_AMBIENT,
            flags: flags_for(waveform),
            ..Default::default()
        };
        self.send_update_ioctl(MXCFB_SEND_UPDATE, &update)
    }

    /// Issue the modern `MXCFB_SEND_UPDATE_REX` (80-byte struct). Returns whether
    /// the ioctl succeeded.
    fn send_update_rex(
        &self,
        region: UpdateRect,
        waveform: u32,
        mode: u32,
        marker: u32,
    ) -> Result<(), i32> {
        let (hist_bw, hist_gray) = hist_modes(waveform);
        let update = UpdateRequestRex {
            update_region: region,
            waveform_mode: waveform,
            update_mode: mode,
            update_marker: marker,
            temperature: TEMP_USE_AMBIENT,
            flags: flags_for(waveform),
            hist_bw_waveform_mode: hist_bw,
            hist_gray_waveform_mode: hist_gray,
            ..Default::default()
        };
        self.send_update_ioctl(MXCFB_SEND_UPDATE_REX, &update)
    }

    /// Issue `MXCFB_SEND_UPDATE_MTK` (96-byte struct, MediaTek devices).
    /// Returns whether the ioctl succeeded.
    fn send_update_mtk(
        &self,
        region: UpdateRect,
        waveform: u32,
        mode: u32,
        marker: u32,
    ) -> Result<(), i32> {
        let (hist_bw, hist_gray) = hist_modes(waveform);
        let update = UpdateRequestMtk {
            update_region: region,
            waveform_mode: waveform,
            update_mode: mode,
            update_marker: marker,
            temperature: TEMP_USE_AMBIENT,
            flags: flags_for(waveform),
            hist_bw_waveform_mode: hist_bw,
            hist_gray_waveform_mode: hist_gray,
            ..Default::default()
        };
        self.send_update_ioctl(MXCFB_SEND_UPDATE_MTK, &update)
    }

    /// Issue `MXCFB_SEND_UPDATE_ZELDA` (88-byte struct, KOA2/KOA3 — Oasis 2/3).
    /// Returns whether the ioctl succeeded.
    fn send_update_zelda(
        &self,
        region: UpdateRect,
        waveform: u32,
        mode: u32,
        marker: u32,
    ) -> Result<(), i32> {
        let (hist_bw, hist_gray) = hist_modes(waveform);
        let update = UpdateRequestZelda {
            update_region: region,
            waveform_mode: waveform,
            update_mode: mode,
            update_marker: marker,
            temperature: TEMP_USE_AMBIENT,
            flags: flags_for(waveform),
            hist_bw_waveform_mode: hist_bw,
            hist_gray_waveform_mode: hist_gray,
            ..Default::default()
        };
        self.send_update_ioctl(MXCFB_SEND_UPDATE_ZELDA, &update)
    }

    /// Full-screen GC16 refresh
    pub(crate) fn refresh_full(&self) {
        eprintln!(
            "[{}] [fb] 整屏 GC16 marker={}",
            crate::platform::hms(),
            self.next_marker_id.get() + 1
        );
        self.submit(
            UpdateRect {
                top: 0,
                left: 0,
                width: self.width,
                height: self.height,
            },
            WAVEFORM_MODE_GC16,
            UPDATE_MODE_FULL,
        );
    }

    /// 等**最近一次**更新画完（挂起 SoC 前调，别让面板在刷新中途被冻住）。
    pub(crate) fn wait_for_update_complete(&self) {
        let marker = self.last_marker.get();
        if marker != 0 {
            self.wait_complete(marker);
            self.waited_marker.set(marker);
        }
    }

    /// 局部刷新一块脏矩形。
    ///
    /// 做法对齐 `bible-kindle/src/device/fb.rs`（和 KOReader）：
    ///
    /// 1. **矩形按 8 像素对齐**（EPDC/PxP 要求）再提交；
    /// 2. **接近整屏的脏矩形当"翻页"处理**：区域直接给**整屏**、波形
    ///    REAGL + `UPDATE_MODE_FULL`。真机 PW3 上 `bible-kindle` 翻页
    ///    `blit 整屏 + partial_refresh(0,0,w,h)` 就是这个组合：不闪、也没有
    ///    GL16 那种半秒重影。之前我们用 REAGL 会黑闪，差别就在这里
    ///    （提交的是未对齐的**部分**区域）；
    /// 3. 小区域（菜单/高亮/状态栏）同样 REAGL + FULL + 对齐矩形；
    /// 4. 每次提交后 `WAIT_FOR_UPDATE_COMPLETE`（失败就睡 120ms，别卡 UI）。
    ///
    /// `gray_ratio`（脏区域里"中间灰"像素占比）只在 `WEREAD_FB_WAVE` 显式
    /// 指定 `du`/`gl16` 时用得上，默认路径不看它 —— 保留统计是为了排查。
    pub(crate) fn refresh_region(
        &self,
        origin: slint::PhysicalPosition,
        size: slint::PhysicalSize,
        gray_ratio: f32,
        use_du: bool,
    ) {
        if size.width == 0 || size.height == 0 {
            return;
        }
        // 8 像素对齐（向内/向外都取整到 8 的倍数，再夹到屏幕内）。
        let x = (origin.x.max(0) as u32) & !7;
        let y = (origin.y.max(0) as u32) & !7;
        let x1 = ((origin.x.max(0) as u32 + size.width + 7) & !7).min(self.width);
        let y1 = ((origin.y.max(0) as u32 + size.height + 7) & !7).min(self.height);
        if x1 <= x || y1 <= y {
            return;
        }
        let aligned = UpdateRect {
            top: y,
            left: x,
            width: x1 - x,
            height: y1 - y,
        };
        let screen_area = (self.width as u64) * (self.height as u64);
        let dirty_area = (aligned.width as u64) * (aligned.height as u64);
        // 脏区域盖住屏幕 40% 以上 → 当作"翻页"：整屏刷。
        let page_turn = screen_area > 0 && dirty_area * 100 >= screen_area * 40;
        let region = if page_turn {
            UpdateRect {
                top: 0,
                left: 0,
                width: self.width,
                height: self.height,
            }
        } else {
            aligned
        };
        // 每帧一行（翻页一页一行）：真机翻页有问题时，这行 + `[fb] 整屏 GC16`
        // 就能判断到底是哪个波形、哪块区域。
        let announce = |wave: &str, note: &str| {
            eprintln!(
                "[{}] [fb] 局部刷 波形={wave}{note} marker={} 区域={}x{}@({},{}) 灰占比={:.3}",
                crate::platform::hms(),
                self.last_marker.get(),
                region.width,
                region.height,
                region.left,
                region.top,
                gray_ratio
            );
        };
        let force = std::env::var("WEREAD_FB_WAVE").unwrap_or_default();
        let probed = self.update_variant.get().is_some();

        if use_du {
            match self.submit(region, WAVEFORM_MODE_DU, UPDATE_MODE_PARTIAL) {
                Submit::Ok => {
                    announce("DU", "(2级,已阈值黑白,最快,无残影)");
                    return;
                }
                Submit::Unsupported if probed => log::warn!("DU 被内核拒绝，退回 16 级波形"),
                _ => {}
            }
        }
        if force == "gl16fast" {
            let _ = self.submit(region, WAVEFORM_MODE_GL16_FAST, UPDATE_MODE_PARTIAL);
            announce("GL16_FAST", "(16级快版)");
            return;
        }
        if force == "a2" {
            let _ = self.submit(region, WAVEFORM_MODE_A2, UPDATE_MODE_PARTIAL);
            announce("A2", "(2级,动画)");
            return;
        }
        if force == "gl16" {
            if self.submit(region, WAVEFORM_MODE_GL16, UPDATE_MODE_PARTIAL) == Submit::Ok {
                announce("GL16", "(16级,不闪,约0.5s重影)");
                return;
            }
        }
        // 16 级波形（灰阶内容：插图/表格/照片）。
        // **先 GL16**（不闪；代价是 ~0.5s 的新旧叠影），再退 REAGL + FULL。
        // 真机实测 REAGL 大面积会黑闪，所以只在 GL16 被内核拒绝时才用它。
        if (force.is_empty() || force == "gl16" || force == "reagl") && self.gl16_ok.get() {
            match self.submit(region, WAVEFORM_MODE_GL16, UPDATE_MODE_PARTIAL) {
                Submit::Ok => {
                    announce("GL16", "(16级,不闪,约0.5s叠影)");
                    return;
                }
                Submit::Unsupported if probed => {
                    self.gl16_ok.set(false);
                    log::warn!("GL16 被内核拒绝，局部刷新退回 REAGL");
                }
                _ => {}
            }
        }
        if (force.is_empty() || force == "reagl") && self.reagl_ok.get() {
            match self.submit(region, WAVEFORM_MODE_REAGL, UPDATE_MODE_FULL) {
                Submit::Ok => {
                    announce(
                        "REAGL",
                        if page_turn {
                            "(整屏页翻)"
                        } else {
                            "(局部)"
                        },
                    );
                    return;
                }
                Submit::Unsupported if probed => {
                    self.reagl_ok.set(false);
                    log::warn!("REAGL 被内核拒绝，局部刷新退回 AUTO");
                }
                _ => {}
            }
        }
        let auto = self.submit(region, WAVEFORM_MODE_AUTO, UPDATE_MODE_PARTIAL);
        announce(
            "AUTO",
            if auto == Submit::Ok {
                "(驱动自选,可能闪,partial)"
            } else {
                "(提交失败!)"
            },
        );
    }
}

impl Drop for Framebuffer {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.map as *mut libc::c_void, self.len) };
    }
}
