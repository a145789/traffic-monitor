use std::cell::{Cell, RefCell};
use std::fmt::Write as _;
use std::sync::atomic::Ordering;
use windows::Win32::Foundation::{COLORREF, HWND, RECT, SIZE};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontIndirectW, CreateSolidBrush,
    DRAW_TEXT_FORMAT, DT_LEFT, DT_RIGHT, DeleteDC, DeleteObject, ETO_CLIPPED, ExtTextOutW,
    FillRect, GetTextExtentPoint32W, GetTextMetricsW, GetWindowDC, HBITMAP, HBRUSH, HDC, HFONT,
    HGDIOBJ, LOGFONTW, NONANTIALIASED_QUALITY, ReleaseDC, SRCCOPY, SelectObject, SetBkMode,
    SetTextColor, TEXTMETRICW, TRANSPARENT,
};
use windows::core::PCWSTR;

use crate::config::{
    COLOR_DARK_TEXT, COLOR_KEY, COLOR_LIGHT_TEXT, DISPLAY_HEIGHT, DISPLAY_WIDTH, FONT_BASE_SIZE,
    FONT_FACE_NAME, FONT_WEIGHT_NORMAL, LAYOUT_ARROW_GAP, LAYOUT_LEFT_MARGIN, LAYOUT_SPEED_MARGIN,
    LAYOUT_VALUE_GAP, REG_PATH_PERSONALIZE,
};
use crate::state::{CPU_USAGE, MEM_USAGE, NET_SPEED_DOWN, NET_SPEED_UP};
use crate::util::{copy_wide_truncated, diag, dpi_scaled, log_event, reg_read_dword, to_wide};

const ARROW_UP: [u16; 1] = [0x2191];
const ARROW_DOWN: [u16; 1] = [0x2193];
const LABEL_CPU: &[u16] = &[b'C' as u16, b'P' as u16, b'U' as u16, b':' as u16];
const LABEL_MEM: &[u16] = &[b'M' as u16, b'E' as u16, b'M' as u16, b':' as u16];
const VALUE_WIDTH_SAMPLE: [u16; 4] = [b'1' as u16, b'0' as u16, b'0' as u16, b'%' as u16];

const KIB: u64 = 1024;
const MIB: u64 = KIB * 1024;
const GIB: u64 = MIB * 1024;

/// 各档位最大输入探针（由 `format_speed_wide` 产出最宽文本用于预留网速列宽）。
const SPEED_WIDTH_SAMPLES: [u32; 4] = [1023, (MIB - 1) as u32, (GIB - 1) as u32, u32::MAX];

thread_local! {
    static RENDERER: RefCell<Option<Renderer>> = const { RefCell::new(None) };
    static LAST_RENDERED_VALUES: Cell<Option<DisplayValues>> = const { Cell::new(None) };
}

pub fn set_renderer(renderer: Renderer) {
    RENDERER.with(|r| *r.borrow_mut() = Some(renderer));
}

/// 在 UI 线程上访问渲染器；用 `try_borrow_mut` 防止重入 panic（release 为 abort）。
pub fn with_renderer(f: impl FnOnce(&mut Renderer)) {
    RENDERER.with(|r| {
        let Ok(mut borrowed) = r.try_borrow_mut() else {
            log_event!("渲染器重入被跳过");
            return;
        };
        if let Some(renderer) = borrowed.as_mut() {
            f(renderer);
        }
    });
}

pub fn take_renderer() {
    RENDERER.with(|r| {
        let _ = r.borrow_mut().take();
    });
}

/// 渲染资源是否已按窗口有效 DPI 构建；`None` 表示未初始化或重入借用中。
pub fn bitmap_dpi_matches(hwnd: HWND) -> Option<bool> {
    let effective = crate::window::effective_dpi(hwnd);
    RENDERER.with(|r| r.try_borrow().ok()?.as_ref().map(|r| r.dpi == effective))
}

/// 位图 DPI 是否落后于 `window::effective_dpi`（嵌入后 DPI 变化的唯一发现路径）。
pub fn dpi_is_stale(hwnd: HWND) -> bool {
    matches!(bitmap_dpi_matches(hwnd), Some(false))
}

pub fn invalidate_if_values_changed(hwnd: HWND) {
    let values = DisplayValues::load();
    let changed = LAST_RENDERED_VALUES.with(|last| last.get() != Some(values));
    if changed {
        crate::window::invalidate_window(hwnd);
    }
}

pub struct Renderer {
    hdc_mem: HDC,
    hbitmap: HBITMAP,
    hfont: HFONT,
    old_bitmap: HGDIOBJ,
    old_font: HGDIOBJ,
    hbrush: HBRUSH,
    text_color: COLORREF,
    width: i32,
    height: i32,
    /// 当前位图/字体/布局构建时采用的有效 DPI（真值源：`window::effective_dpi`）。
    dpi: u32,
    layout: Layout,
    buf: Vec<u16>,
    /// 复用十进制格式化缓冲（渲染热路径零分配）。
    scratch: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct DisplayValues {
    speed_up: u32,
    speed_down: u32,
    cpu: u32,
    mem: u32,
}

impl DisplayValues {
    /// 本值为跨 tick 拼接快照，禁止基于「快照一致」写更强的去重逻辑。
    fn load() -> Self {
        Self {
            speed_up: NET_SPEED_UP.load(Ordering::Relaxed),
            speed_down: NET_SPEED_DOWN.load(Ordering::Relaxed),
            cpu: CPU_USAGE.load(Ordering::Relaxed),
            mem: MEM_USAGE.load(Ordering::Relaxed),
        }
    }
}

/// 独占 GDI 句柄守卫：`new` 仅接受有效句柄，`into_raw` 交出所有权，`Drop` 配对释放一次。
macro_rules! gdi_guard {
    (dc $name:ident($ty:ty)) => {
        gdi_guard!(@struct $name($ty));
        impl Drop for $name {
            fn drop(&mut self) {
                // SAFETY: 句柄由 CreateCompatibleDC 创建且由本守卫独占，Drop 只执行一次；
                // DC 中无本守卫仍负责且被选中的对象（构造失败路径尚未选入或已回滚），DeleteDC 配对释放。
                let _ = unsafe { DeleteDC(self.0) };
            }
        }
    };
    (obj $name:ident($ty:ty)) => {
        gdi_guard!(@struct $name($ty));
        impl Drop for $name {
            fn drop(&mut self) {
                // SAFETY: 句柄由对应创建 API 成功返回且由本守卫独占，Drop 只执行一次；
                // 已换出时 DeleteObject 配对释放；若仍被选中则仅静默失败，不产生内存不安全。
                let _ = unsafe { DeleteObject(self.0.into()) };
            }
        }
    };
    (@struct $name:ident($ty:ty)) => {
        struct $name($ty);

        impl $name {
            fn new(handle: $ty) -> Option<Self> {
                (!handle.is_invalid()).then_some(Self(handle))
            }

            fn into_raw(self) -> $ty {
                std::mem::ManuallyDrop::new(self).0
            }
        }
    };
}

gdi_guard!(dc OwnedDc(HDC));
gdi_guard!(obj OwnedBitmap(HBITMAP));
gdi_guard!(obj OwnedFont(HFONT));
gdi_guard!(obj OwnedBrush(HBRUSH));

/// 选入 GDI 对象至 DC 并返回旧对象。
/// # Safety
/// `hdc` 与 `obj` 须有效且 `obj` 未被任何 DC 选中。
unsafe fn select_or_fail(hdc: HDC, obj: HGDIOBJ) -> Result<HGDIOBJ, ()> {
    // SAFETY: 前提由调用方保证；SelectObject 为同步调用，不保留参数指针。
    let old = unsafe { SelectObject(hdc, obj) };
    if old.is_invalid() { Err(()) } else { Ok(old) }
}

/// 原子交换位图与字体；第二步失败时须先将旧位图选回 DC（否则新位图无法 `DeleteObject`）。
/// # Safety
/// `hdc` 须为有效内存 DC；两新对象须有效且未被选中。
unsafe fn swap_dpi_objects(
    hdc: HDC,
    new_bitmap: HGDIOBJ,
    new_font: HGDIOBJ,
) -> Result<(HGDIOBJ, HGDIOBJ), &'static str> {
    let old_bitmap = unsafe { select_or_fail(hdc, new_bitmap) }.map_err(|()| "选入位图失败")?;

    let Ok(old_font) = (unsafe { select_or_fail(hdc, new_font) }) else {
        // SAFETY: old_bitmap 是刚换出、尚未删除的有效对象。
        // 回滚失败等价于本进程不再持有可信 DC 状态（DC 里选中 new_bitmap，而字段仍
        // 指向 old_bitmap——正是本函数要消灭的分叉），故只留痕不掩盖。
        if unsafe { SelectObject(hdc, old_bitmap) }.is_invalid() {
            diag!("对象交换失败: 回滚位图交换失败，DC 状态不可信");
        }
        return Err("选入字体失败");
    };

    Ok((old_bitmap, old_font))
}

/// 临时屏幕 DC 守卫：构造时通过 `GetWindowDC(null)` 获取，`Drop` 时 `ReleaseDC`。
/// 与 GDI 独占对象守卫分离：它是借来的 DC，配对释放 API 是 `ReleaseDC` 而非 `DeleteDC`。
struct ScreenDcGuard {
    hdc: HDC,
}

impl ScreenDcGuard {
    fn acquire() -> Option<Self> {
        // SAFETY: 传入 nullptr 句柄获取整个桌面屏幕的 HDC，是 Win32 获取
        // 兼容 GDI 资源所需源 DC 的标准方式。失败时返回无效句柄。
        let hdc = unsafe { GetWindowDC(Some(HWND(std::ptr::null_mut()))) };
        (!hdc.is_invalid()).then_some(Self { hdc })
    }
}

impl Drop for ScreenDcGuard {
    fn drop(&mut self) {
        // SAFETY: self.hdc 来自 `GetWindowDC(HWND=null)`，配对释放 API 是
        // `ReleaseDC` 且必须传入相同的 HWND（桌面 nullptr）。
        unsafe {
            let _ = ReleaseDC(Some(HWND(std::ptr::null_mut())), self.hdc);
        }
    }
}

impl Renderer {
    pub fn new() -> Result<Self, String> {
        let screen_dc = ScreenDcGuard::acquire().ok_or("无法获取屏幕设备上下文".to_string())?;

        // SAFETY: screen_dc.hdc 有效。
        let dc = OwnedDc::new(unsafe { CreateCompatibleDC(Some(screen_dc.hdc)) })
            .ok_or("无法创建兼容内存 DC".to_string())?;

        // 兼容位图须取屏幕 DC（而非内存 DC）以匹配屏幕颜色格式。
        // SAFETY: screen_dc.hdc 有效；尺寸为正常量。
        let bitmap = OwnedBitmap::new(unsafe {
            CreateCompatibleBitmap(screen_dc.hdc, DISPLAY_WIDTH, DISPLAY_HEIGHT)
        })
        .ok_or("无法创建兼容位图".to_string())?;

        let font = OwnedFont::new(create_font(FONT_BASE_SIZE)).ok_or("无法创建字体".to_string())?;

        let brush = OwnedBrush::new(unsafe { CreateSolidBrush(COLORREF(COLOR_KEY)) })
            .ok_or("无法创建背景刷子".to_string())?;

        // SAFETY: dc.0 为刚创建的有效内存 DC；bitmap.0 / font.0 为刚创建的有效独占对象。
        let (old_bitmap, old_font) =
            unsafe { swap_dpi_objects(dc.0, bitmap.0.into(), font.0.into()) }
                .map_err(str::to_string)?;

        // SAFETY: dc.0 有效。
        let _ = unsafe { SetBkMode(dc.0, TRANSPARENT) };

        let layout = Layout::measure(dc.0, DISPLAY_WIDTH, DISPLAY_HEIGHT);

        drop(screen_dc);

        Ok(Self {
            hdc_mem: dc.into_raw(),
            hbitmap: bitmap.into_raw(),
            hfont: font.into_raw(),
            old_bitmap,
            old_font,
            hbrush: brush.into_raw(),
            text_color: COLORREF(COLOR_LIGHT_TEXT),
            width: DISPLAY_WIDTH,
            height: DISPLAY_HEIGHT,
            // 初始位图/字体按 96-DPI 基准常量创建；真实 DPI 由启动路径的
            // `update_dpi` 提交并覆盖此值。
            dpi: 96,
            layout,
            buf: Vec::with_capacity(32),
            scratch: String::with_capacity(8),
        })
    }

    pub fn update_text_color(&mut self) {
        self.text_color = COLORREF(if is_system_light_theme() {
            COLOR_DARK_TEXT
        } else {
            COLOR_LIGHT_TEXT
        });
    }

    /// 百分比文本（钳制至 `0%`–`100%`，匹配按 `100%` 预留的列宽）。
    fn format_percent_wide<'a>(
        buf: &'a mut Vec<u16>,
        scratch: &mut String,
        value: u32,
    ) -> &'a [u16] {
        buf.clear();
        push_decimal_wide(buf, scratch, u64::from(value.min(100)));
        buf.push(b'%' as u16);
        buf
    }

    /// 网速文本（纯整数定点四舍五入，无小数）；KB/MB 档钳制 1023 以保持换档单调。
    fn format_speed_wide<'a>(
        buf: &'a mut Vec<u16>,
        scratch: &mut String,
        bytes_per_sec: u32,
    ) -> &'a [u16] {
        buf.clear();
        let bytes = bytes_per_sec as u64;
        let (value, unit): (u64, &str) = if bytes < KIB {
            (bytes, " B/s")
        } else if bytes < MIB {
            (((bytes + KIB / 2) / KIB).min(1023), " KB/s")
        } else if bytes < GIB {
            (((bytes + MIB / 2) / MIB).min(1023), " MB/s")
        } else {
            // 万兆链路满速是 1.25e9 B/s：没有这一档就只能显示成 4 位数的 MB。
            ((bytes + GIB / 2) / GIB, " GB/s")
        };
        push_decimal_wide(buf, scratch, value);
        buf.extend(unit.encode_utf16());
        buf
    }

    pub fn render(&mut self, hdc: HDC) {
        let rect = RECT {
            left: 0,
            top: 0,
            right: self.width,
            bottom: self.height,
        };

        let values = DisplayValues::load();

        let Layout {
            cpu_label_left,
            mem_label_left,
            label_right,
            value_left,
            value_right,
            arrow_left,
            arrow_right,
            speed_right,
            half_height: half,
            top_text_y: top_y,
            bottom_text_y: low_y,
        } = self.layout;
        let (dc, h) = (self.hdc_mem, self.height);

        // SAFETY: self.hdc_mem 为本结构体独占的内存 DC，self.hbrush 为本结构体独占的刷子，
        // 两者在调用期间均存活；rect 在栈上且调用期间有效；FillRect 为同步调用，不保留指针。
        let _ = unsafe { FillRect(self.hdc_mem, &rect, self.hbrush) };
        // SAFETY: self.hdc_mem 有效。
        let _ = unsafe { SetTextColor(self.hdc_mem, self.text_color) };

        let bounds = (arrow_left, 0, arrow_right, half);
        draw_cell(dc, &ARROW_UP, bounds, DT_LEFT, top_y);
        let up_val = Self::format_speed_wide(&mut self.buf, &mut self.scratch, values.speed_up);
        let bounds = (arrow_right, 0, speed_right, half);
        draw_cell(dc, up_val, bounds, DT_RIGHT, top_y);

        let bounds = (arrow_left, half, arrow_right, h);
        draw_cell(dc, &ARROW_DOWN, bounds, DT_LEFT, low_y);
        let down_val = Self::format_speed_wide(&mut self.buf, &mut self.scratch, values.speed_down);
        let bounds = (arrow_right, half, speed_right, h);
        draw_cell(dc, down_val, bounds, DT_RIGHT, low_y);

        let bounds = (cpu_label_left, 0, label_right + 1, half);
        draw_cell(dc, LABEL_CPU, bounds, DT_LEFT, top_y);
        let cpu_value = Self::format_percent_wide(&mut self.buf, &mut self.scratch, values.cpu);
        let bounds = (value_left, 0, value_right + 1, half);
        draw_cell(dc, cpu_value, bounds, DT_RIGHT, top_y);

        let bounds = (mem_label_left, half, label_right + 1, h);
        draw_cell(dc, LABEL_MEM, bounds, DT_LEFT, low_y);
        let mem_value = Self::format_percent_wide(&mut self.buf, &mut self.scratch, values.mem);
        let bounds = (value_left, half, value_right + 1, h);
        draw_cell(dc, mem_value, bounds, DT_RIGHT, low_y);

        // SAFETY: hdc 为调用方在本次同步调用期间有效的目标 DC，self.hdc_mem 为本结构体独占的内存 DC；
        // 坐标与尺寸基于 self.width / self.height，与当前选入位图一致；BitBlt 不保留指针。
        let copied = unsafe {
            BitBlt(
                hdc,
                0,
                0,
                self.width,
                self.height,
                Some(self.hdc_mem),
                0,
                0,
                SRCCOPY,
            )
            .is_ok()
        };
        if copied {
            LAST_RENDERED_VALUES.with(|last| last.set(Some(values)));
        }
    }

    /// 按 `window::effective_dpi` 重建位图/字体并缓存布局；失败保持旧尺寸（调用方须回滚窗口尺寸）。
    pub fn update_dpi(&mut self, hwnd: HWND) -> bool {
        let dpi = crate::window::effective_dpi(hwnd);
        let width = dpi_scaled(DISPLAY_WIDTH, dpi);
        let height = dpi_scaled(DISPLAY_HEIGHT, dpi);
        let font_size = dpi_scaled(FONT_BASE_SIZE, dpi);

        let Some(screen_dc) = ScreenDcGuard::acquire() else {
            diag!("DPI 更新失败: 无法获取屏幕 DC");
            return false;
        };

        // SAFETY: screen_dc.hdc 有效。
        let Some(new_bitmap) =
            OwnedBitmap::new(unsafe { CreateCompatibleBitmap(screen_dc.hdc, width, height) })
        else {
            diag!("DPI 更新失败: 无法创建 {width}x{height} 兼容位图");
            return false;
        };

        drop(screen_dc);

        let Some(new_font) = OwnedFont::new(create_font(font_size)) else {
            diag!("DPI 更新失败: 无法创建字号 {font_size} 字体");
            return false;
        };

        // SAFETY: self.hdc_mem 有效；new_bitmap/new_font 为刚创建的独占对象；
        // swap_dpi_objects 验证了两次交换都成功，故 old_bitmap/old_font 是已脱离 DC 的
        // self.hbitmap/self.hfont，可安全 DeleteObject。
        let (old_bitmap, old_font) =
            match unsafe { swap_dpi_objects(self.hdc_mem, new_bitmap.0.into(), new_font.0.into()) }
            {
                Ok(old) => old,
                Err(e) => {
                    diag!("DPI 更新失败: {e}");
                    return false;
                }
            };

        let _ = unsafe { DeleteObject(old_bitmap) };
        let _ = unsafe { DeleteObject(old_font) };
        self.hbitmap = new_bitmap.into_raw();
        self.hfont = new_font.into_raw();

        self.width = width;
        self.height = height;
        self.dpi = dpi;
        self.layout = Layout::measure(self.hdc_mem, width, height);

        // hdc_mem 常驻：背景模式只需 new() 设一次，此处仅换位图/字体。
        true
    }

    /// 当前位图尺寸（物理像素）。DPI 资源重建失败时窗口须回滚到该尺寸，
    /// 保证 BitBlt 源（位图）与目标（窗口）一致。
    pub fn bitmap_size(&self) -> (i32, i32) {
        (self.width, self.height)
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        // SAFETY:
        // 1. self.hdc_mem 是有效持有的内存设备上下文。还原最初选入上下文的 stock 默认
        //    位图 self.old_bitmap 与 stock 字体 self.old_font，避免 DeleteDC 因仍持有
        //    独占对象而拒绝释放。
        // 2. self.hfont、self.hbitmap、self.hbrush 均由本结构体独占，已被还原出 DC，
        //    可用 DeleteObject 安全归还系统图形资源。DeleteDC 最后释放 DC 本身。
        unsafe {
            let _ = SelectObject(self.hdc_mem, self.old_bitmap);
            let _ = SelectObject(self.hdc_mem, self.old_font);

            let _ = DeleteObject(self.hfont.into());
            let _ = DeleteObject(self.hbitmap.into());
            let _ = DeleteObject(self.hbrush.into());
            let _ = DeleteDC(self.hdc_mem);
        }
    }
}

/// 双列物理像素布局（值类型，随 DPI 整体重算）；`width` 须传已舍入的实际宽度。
#[derive(Clone, Copy)]
struct Layout {
    cpu_label_left: i32,
    mem_label_left: i32,
    label_right: i32,
    value_left: i32,
    value_right: i32,
    arrow_left: i32,
    arrow_right: i32,
    speed_right: i32,
    half_height: i32,
    /// 上下两行顶边 y：`(行高 - tmHeight) / 2` 向零截断（与 `DrawTextW(DT_VCENTER|DT_SINGLELINE)` 像素一致）。
    top_text_y: i32,
    bottom_text_y: i32,
}

impl Layout {
    /// 在已选入字体的 `hdc` 上实测各列边界。绘制矩形右侧多留 1px 以避免量宽/绘制取整差裁字。
    fn measure(hdc: HDC, width: i32, height: i32) -> Self {
        let scale = width as f64 / DISPLAY_WIDTH as f64;

        let cpu_label_width = measure_wide(hdc, LABEL_CPU);
        let mem_label_width = measure_wide(hdc, LABEL_MEM);
        let label_width = cpu_label_width.max(mem_label_width);
        let value_width = measure_wide(hdc, &VALUE_WIDTH_SAMPLE);
        // 箭头列宽 = 字形实测宽 + 固定间距：间距算进列宽，右对齐的速率字段才不会碰到箭头。
        let arrow_width =
            measure_wide(hdc, &ARROW_UP) + (LAYOUT_ARROW_GAP as f64 * scale).round() as i32;
        let speed_width = {
            let mut speed_buf = Vec::with_capacity(16);
            let mut scratch = String::with_capacity(8);
            SPEED_WIDTH_SAMPLES
                .iter()
                .map(|bytes| {
                    let text = Renderer::format_speed_wide(&mut speed_buf, &mut scratch, *bytes);
                    measure_wide(hdc, text)
                })
                .max()
                .unwrap_or(0)
        };

        let mut tm = TEXTMETRICW::default();
        // SAFETY: hdc 有效且已选入目标字体；tm 在栈上，GetTextMetricsW 同步写入。
        let _ = unsafe { GetTextMetricsW(hdc, &mut tm) };
        let half_height = height / 2;

        let label_right = (LAYOUT_LEFT_MARGIN as f64 * scale).round() as i32 + label_width;
        let value_left = label_right + (LAYOUT_VALUE_GAP as f64 * scale).round() as i32;
        let value_right = value_left + value_width;
        let speed_right = width - (LAYOUT_SPEED_MARGIN as f64 * scale).round() as i32;
        let arrow_left = speed_right - (arrow_width + speed_width);

        Self {
            cpu_label_left: label_right - cpu_label_width,
            mem_label_left: label_right - mem_label_width,
            label_right,
            value_left,
            value_right,
            arrow_left,
            arrow_right: arrow_left + arrow_width,
            speed_right,
            half_height,
            top_text_y: (half_height - tm.tmHeight) / 2,
            bottom_text_y: half_height + ((height - half_height) - tm.tmHeight) / 2,
        }
    }
}

/// 在 `(left, top)-(right, bottom)` 列边界矩形内绘制单行文本。
fn draw_cell(
    hdc: HDC,
    text: &[u16],
    bounds: (i32, i32, i32, i32),
    align: DRAW_TEXT_FORMAT,
    text_y: i32,
) {
    let (left, top, right, bottom) = bounds;
    let rect = RECT {
        left,
        top,
        right,
        bottom,
    };
    draw_text(hdc, text, &rect, align, text_y);
}

/// 用 `ExtTextOutW` 绘制单行文本（`ETO_CLIPPED`，无 `&` 前缀解析）；像素一致性由单测锁定。
fn draw_text(hdc: HDC, text: &[u16], rect: &RECT, align: DRAW_TEXT_FORMAT, text_y: i32) {
    let x = if align == DT_RIGHT {
        rect.right - measure_wide(hdc, text)
    } else {
        rect.left
    };
    // SAFETY: hdc 有效；rect 在栈上且调用期间有效；text 为调用方在本次同步调用期间保持
    // 有效的 UTF-16 切片，长度与 as_ptr() 所指缓冲区一致；ExtTextOutW 不保留指针。
    unsafe {
        let _ = ExtTextOutW(
            hdc,
            x,
            text_y,
            ETO_CLIPPED,
            Some(rect),
            PCWSTR(text.as_ptr()),
            text.len() as u32,
            None,
        );
    }
}

/// 用 `hdc` 当前选入的字体测量文本宽度（物理像素）。
///
/// 与渲染共用同一个 DC 和字体，量出来的就是实际绘制宽度（`Layout` 的全部列边界都以此为准）。
fn measure_wide(hdc: HDC, text: &[u16]) -> i32 {
    let mut size = SIZE::default();
    // SAFETY: hdc 有效且已选入被测量的字体；text 的指针与长度一致且在同步调用期间有效；
    // size 在栈上，GetTextExtentPoint32W 不保留指针。
    let _ = unsafe { GetTextExtentPoint32W(hdc, text, &mut size) };
    size.cx
}

fn create_font(size: i32) -> HFONT {
    let mut lf = LOGFONTW {
        lfHeight: -size,
        lfWeight: FONT_WEIGHT_NORMAL,
        // NONANTIALIASED_QUALITY：避免 Layered 窗口上 GDI 半透明粉红毛边。
        lfQuality: NONANTIALIASED_QUALITY,
        ..Default::default()
    };
    copy_wide_truncated(&mut lf.lfFaceName, &to_wide(FONT_FACE_NAME));
    // SAFETY: lfFaceName 经上式截断后必含尾 NUL；返回的 HFONT 由调用方独占释放。
    unsafe { CreateFontIndirectW(&lf) }
}

fn is_system_light_theme() -> bool {
    reg_read_dword(REG_PATH_PERSONALIZE, "SystemUsesLightTheme") == Some(1)
}

fn push_decimal_wide(buf: &mut Vec<u16>, scratch: &mut String, value: u64) {
    scratch.clear();
    let _ = write!(scratch, "{value}");
    buf.extend(scratch.encode_utf16());
}

#[cfg(test)]
#[path = "renderer_tests.rs"]
mod tests;
