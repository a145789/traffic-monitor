use super::*;
use windows::Win32::Graphics::Gdi::{GetCurrentObject, GetPixel, OBJ_BITMAP};
use windows::Win32::UI::WindowsAndMessaging::GetDesktopWindow;

fn wide_to_string(wide: &[u16]) -> String {
    String::from_utf16_lossy(wide)
}

fn measure_str(hdc: HDC, text: &str) -> i32 {
    let wide: Vec<u16> = text.encode_utf16().collect();
    measure_wide(hdc, &wide)
}

#[test]
fn test_format_speed_wide_boundaries() {
    let mut buf = Vec::with_capacity(32);
    let mut scratch = String::new();

    assert_eq!(
        wide_to_string(Renderer::format_speed_wide(&mut buf, &mut scratch, 0)),
        "0 B/s"
    );
    assert_eq!(
        wide_to_string(Renderer::format_speed_wide(&mut buf, &mut scratch, 512)),
        "512 B/s"
    );
    assert_eq!(
        wide_to_string(Renderer::format_speed_wide(&mut buf, &mut scratch, 1023)),
        "1023 B/s"
    );
    assert_eq!(
        wide_to_string(Renderer::format_speed_wide(&mut buf, &mut scratch, 1024)),
        "1 KB/s"
    );
    assert_eq!(
        wide_to_string(Renderer::format_speed_wide(&mut buf, &mut scratch, 1536)),
        "2 KB/s"
    );
    assert_eq!(
        wide_to_string(Renderer::format_speed_wide(
            &mut buf,
            &mut scratch,
            1024 * 1024 - 1
        )),
        "1023 KB/s"
    );
    assert_eq!(
        wide_to_string(Renderer::format_speed_wide(
            &mut buf,
            &mut scratch,
            1024 * 1024
        )),
        "1 MB/s"
    );
    assert_eq!(
        wide_to_string(Renderer::format_speed_wide(
            &mut buf,
            &mut scratch,
            1024 * 1024 * 10 + 1024 * 512
        )),
        "11 MB/s"
    );
    assert_eq!(
        wide_to_string(Renderer::format_speed_wide(
            &mut buf,
            &mut scratch,
            1024 * 1024 * 1024 - 1
        )),
        "1023 MB/s"
    );
    assert_eq!(
        wide_to_string(Renderer::format_speed_wide(
            &mut buf,
            &mut scratch,
            1024 * 1024 * 1024
        )),
        "1 GB/s"
    );
    assert_eq!(
        wide_to_string(Renderer::format_speed_wide(
            &mut buf,
            &mut scratch,
            1_250_000_000
        )),
        "1 GB/s"
    );
    assert_eq!(
        wide_to_string(Renderer::format_speed_wide(
            &mut buf,
            &mut scratch,
            u32::MAX
        )),
        "4 GB/s"
    );
}

#[test]
fn test_speed_display_is_monotonic_across_tiers() {
    let limits = [
        (1024u32, "KB/s"),
        (1024 * 1024, "MB/s"),
        (1024 * 1024 * 1024, "GB/s"),
    ];
    let mut buf = Vec::with_capacity(32);
    let mut scratch = String::new();
    for (boundary, _) in limits {
        let below = wide_to_string(Renderer::format_speed_wide(
            &mut buf,
            &mut scratch,
            boundary - 1,
        ));
        let at = wide_to_string(Renderer::format_speed_wide(
            &mut buf,
            &mut scratch,
            boundary,
        ));
        let number = |s: &str| -> u32 { s.split(' ').next().unwrap_or("").parse().unwrap_or(0) };
        assert!(
            number(&below) < 1024,
            "{boundary} B/s 下方显示 {below}，越过了档位量级"
        );
        assert_eq!(number(&at), 1, "{boundary} B/s 处应显示 1：{at}");
    }
}

#[test]
fn test_format_label_and_percent_wide() {
    let mut buf = Vec::new();
    let mut scratch = String::new();
    assert_eq!(wide_to_string(LABEL_CPU), "CPU:");
    assert_eq!(wide_to_string(LABEL_MEM), "MEM:");
    for (value, expected) in [(0, "0%"), (5, "5%"), (50, "50%"), (100, "100%")] {
        assert_eq!(
            wide_to_string(Renderer::format_percent_wide(&mut buf, &mut scratch, value)),
            expected
        );
    }
    assert_eq!(
        wide_to_string(Renderer::format_percent_wide(&mut buf, &mut scratch, 101)),
        "100%"
    );
    assert_eq!(
        wide_to_string(Renderer::format_percent_wide(
            &mut buf,
            &mut scratch,
            u32::MAX
        )),
        "100%"
    );
}

/// 退出前须将原对象换回 DC，否则 `DeleteObject` 对选中对象无效。
fn with_font<T>(font_size: i32, f: impl FnOnce(HDC) -> T) -> T {
    let dc = OwnedDc::new(unsafe { CreateCompatibleDC(None) }).expect("测试环境 GDI 不可用");
    let font = OwnedFont::new(create_font(font_size)).expect("测试环境 GDI 不可用");
    // SAFETY: dc.0 为刚创建的有效内存 DC；font.0 为未被任何 DC 选中的独占对象。
    let old = unsafe { SelectObject(dc.0, font.0.into()) };
    assert!(!old.is_invalid(), "测试环境无法选入字体");
    let result = f(dc.0);
    // SAFETY: old 是本函数换出的原选中对象，仍然有效；换回后 font 才脱离 DC。
    assert!(
        !unsafe { SelectObject(dc.0, old) }.is_invalid(),
        "测试环境无法还原 DC 的选中对象"
    );
    result
}

/// 96–384 DPI 逐档验证列间无重叠且不越出位图边界。
#[test]
fn layout_has_no_overlap_across_dpi() {
    for dpi in 96..=384u32 {
        with_font(dpi_scaled(FONT_BASE_SIZE, dpi), |hdc| {
            let width = dpi_scaled(DISPLAY_WIDTH, dpi);
            let height = dpi_scaled(DISPLAY_HEIGHT, dpi);
            let layout = Layout::measure(hdc, width, height);

            assert!(
                layout.mem_label_left >= 0,
                "dpi {dpi}: 标签越出左边界（mem_label_left={}）",
                layout.mem_label_left
            );
            assert!(
                layout.cpu_label_left > layout.mem_label_left,
                "dpi {dpi}: CPU 不比 MEM 窄，冒号对齐全靠右缘，这里只钉住两者的相对位置"
            );
            assert!(
                layout.value_left > layout.label_right,
                "dpi {dpi}: 数值矩形压到标签矩形"
            );
            assert!(
                layout.arrow_left - layout.value_right >= 6,
                "dpi {dpi}: CPU/MEM 列与网速列之间只剩 {}px",
                layout.arrow_left - layout.value_right
            );
            assert!(
                layout.arrow_right > layout.arrow_left,
                "dpi {dpi}: 箭头列为空"
            );
            assert!(
                layout.speed_right <= width,
                "dpi {dpi}: 网速列越过位图右边界"
            );
            assert_eq!(layout.half_height, height / 2, "dpi {dpi}: 半高错位");
        });
    }
}

#[test]
fn speed_column_fits_every_tier() {
    let mut samples: Vec<u32> = vec![
        0,
        1,
        1023,
        1024,
        1025,
        1024 * 1024 - 1,
        1024 * 1024,
        1024 * 1024 * 1024 - 1,
        1024 * 1024 * 1024,
        u32::MAX,
    ];
    // 全域粗扫：步长取素数，避开档位边界的整数倍，才扫得到档内最宽形态。
    samples.extend((0..=u32::MAX).step_by(65_537));

    with_font(FONT_BASE_SIZE, |hdc| {
        let layout = Layout::measure(hdc, DISPLAY_WIDTH, DISPLAY_HEIGHT);
        let field_width = layout.speed_right - layout.arrow_right;
        let mut buf = Vec::with_capacity(32);
        let mut scratch = String::new();
        for value in samples {
            let text = Renderer::format_speed_wide(&mut buf, &mut scratch, value);
            let shown = wide_to_string(text);
            let text_width = measure_wide(hdc, text);
            assert!(
                text_width <= field_width,
                "网速 {value} B/s 显示为 {shown}（{text_width}px）超过速率列宽 {field_width}px"
            );
        }
    });
}

/// 像素回归：实跑 `Renderer::render` 验证字形未被矩形裁切且未贴边。
#[test]
fn render_keeps_glyphs_inside_bitmap() {
    let mut renderer = Renderer::new().expect("测试环境 GDI 不可用");
    let layout = renderer.layout;
    let (width, height) = renderer.bitmap_size();

    let screen_dc = ScreenDcGuard::acquire().expect("测试环境拿不到屏幕 DC");
    // SAFETY: screen_dc.hdc 有效；尺寸取渲染器位图的实际尺寸。
    let target = OwnedDc::new(unsafe { CreateCompatibleDC(Some(screen_dc.hdc)) })
        .expect("测试环境 GDI 不可用");
    let target_bitmap =
        OwnedBitmap::new(unsafe { CreateCompatibleBitmap(screen_dc.hdc, width, height) })
            .expect("测试环境 GDI 不可用");
    // SAFETY: target.0 有效；target_bitmap.0 未被任何 DC 选中。
    let old_bitmap = unsafe { SelectObject(target.0, target_bitmap.0.into()) };
    assert!(!old_bitmap.is_invalid(), "无法把目标位图选入 DC");

    renderer.render(target.0);

    let row_ink = |y0: i32, y1: i32| -> Option<(i32, i32)> {
        let mut lo = i32::MAX;
        let mut hi = -1;
        for y in y0..y1 {
            for x in 0..width {
                // SAFETY: target.0 有效，坐标落在位图内。
                if unsafe { GetPixel(target.0, x, y) }.0 != COLOR_KEY {
                    lo = lo.min(x);
                    hi = hi.max(x);
                }
            }
        }
        (hi >= 0).then_some((lo, hi))
    };

    let cpu_row = row_ink(0, layout.half_height).expect("CPU 行没有画出任何内容");
    let mem_row = row_ink(layout.half_height, height).expect("MEM 行没有画出任何内容");

    assert!(
        mem_row.0 >= layout.mem_label_left,
        "MEM 行墨迹从 x={} 起，早于实测起点 {}",
        mem_row.0,
        layout.mem_label_left
    );
    assert!(mem_row.0 > 0, "MEM 行贴到了位图左边缘，说明字形被裁");
    assert!(cpu_row.0 > 0, "CPU 行贴到了位图左边缘，说明字形被裁");

    let mem_advance = measure_str(renderer.hdc_mem, "MEM:");
    let mem_label_span = mem_row.1.min(layout.label_right) - mem_row.0 + 1;
    assert!(
        mem_label_span >= mem_advance - 2,
        "MEM 标签被裁：墨迹跨度 {mem_label_span}px，实测 advance {mem_advance}px"
    );

    assert!(
        mem_row.1 <= width - 2,
        "MEM 行墨迹到 x={}，越过右侧留白（位图宽 {width}）",
        mem_row.1
    );

    // SAFETY: old_bitmap 是本用例换出的原选中对象，仍然有效。
    assert!(!unsafe { SelectObject(target.0, old_bitmap) }.is_invalid());
}

#[test]
fn percent_values_are_right_aligned() {
    use crate::state::{CPU_USAGE, MEM_USAGE};

    CPU_USAGE.store(5, Ordering::Relaxed);
    MEM_USAGE.store(100, Ordering::Relaxed);

    let mut renderer = Renderer::new().expect("测试环境 GDI 不可用");
    let layout = renderer.layout;
    let (width, height) = renderer.bitmap_size();

    let screen_dc = ScreenDcGuard::acquire().expect("测试环境拿不到屏幕 DC");
    // SAFETY: screen_dc.hdc 有效；尺寸取渲染器位图的实际尺寸。
    let target = OwnedDc::new(unsafe { CreateCompatibleDC(Some(screen_dc.hdc)) })
        .expect("测试环境 GDI 不可用");
    let target_bitmap =
        OwnedBitmap::new(unsafe { CreateCompatibleBitmap(screen_dc.hdc, width, height) })
            .expect("测试环境 GDI 不可用");
    // SAFETY: target.0 有效；target_bitmap.0 未被任何 DC 选中。
    let old_bitmap = unsafe { SelectObject(target.0, target_bitmap.0.into()) };
    assert!(!old_bitmap.is_invalid(), "无法把目标位图选入 DC");

    renderer.render(target.0);

    let value_ink = |y0: i32, y1: i32| -> (i32, i32) {
        let mut lo = i32::MAX;
        let mut hi = -1;
        for y in y0..y1 {
            for x in layout.value_left..=layout.value_right {
                // SAFETY: target.0 有效，坐标落在位图内。
                if unsafe { GetPixel(target.0, x, y) }.0 != COLOR_KEY {
                    lo = lo.min(x);
                    hi = hi.max(x);
                }
            }
        }
        (lo, hi)
    };
    let cpu = value_ink(0, layout.half_height);
    let mem = value_ink(layout.half_height, height);
    assert!(cpu.1 >= 0 && mem.1 >= 0, "数值列没有画出墨迹");
    assert!(
        (cpu.1 - mem.1).abs() <= 1,
        "两行百分比右缘不同列：cpu={} mem={}",
        cpu.1,
        mem.1
    );
    assert!(
        cpu.0 > mem.0,
        "个位数左缘应更靠右：cpu={} mem={}",
        cpu.0,
        mem.0
    );
    assert!(
        mem.1 >= layout.value_right - 2,
        "百分比右缘未顶到字段右界：{} vs {}",
        mem.1,
        layout.value_right
    );

    // SAFETY: old_bitmap 是本用例换出的原选中对象，仍然有效。
    assert!(!unsafe { SelectObject(target.0, old_bitmap) }.is_invalid());
}

#[test]
fn test_dpi_swap_rejects_failed_select() {
    let hwnd = unsafe { GetDesktopWindow() };
    let mut renderer = Renderer::new().expect("测试环境 GDI 不可用");
    // 先断言屏幕 DC 可用，确保失败来自选入判别而非更早的创建阶段。
    assert!(
        ScreenDcGuard::acquire().is_some(),
        "测试环境拿不到屏幕 DC，本用例会退化为空转"
    );
    let size_before = renderer.bitmap_size();
    let real_dc = renderer.hdc_mem;
    renderer.hdc_mem = HDC::default();
    let updated = renderer.update_dpi(hwnd);
    let size_after = renderer.bitmap_size();
    // 先还原真实 DC，确保失败时 Drop 也在有效 DC 上执行完整释放序。
    renderer.hdc_mem = real_dc;
    assert!(!updated);
    assert_eq!(size_after, size_before);

    // SAFETY: real_dc 是本测试持有且有效的内存 DC，GetCurrentObject 为查询型调用。
    let selected_bitmap = unsafe { GetCurrentObject(real_dc, OBJ_BITMAP) };
    assert_eq!(selected_bitmap.0, renderer.hbitmap.0);
}

#[test]
fn test_dpi_swap_rolls_back_bitmap_when_second_select_fails() {
    let dc = OwnedDc::new(unsafe { CreateCompatibleDC(None) }).expect("测试环境 GDI 不可用");
    let old_bitmap = OwnedBitmap::new(unsafe { CreateCompatibleBitmap(dc.0, 1, 1) })
        .expect("测试环境 GDI 不可用");
    let new_bitmap = OwnedBitmap::new(unsafe { CreateCompatibleBitmap(dc.0, 4, 4) })
        .expect("测试环境 GDI 不可用");

    // SAFETY: dc.0 有效，old_bitmap 为有效独占对象。
    let stock = unsafe { SelectObject(dc.0, old_bitmap.0.into()) };
    assert!(!stock.is_invalid(), "基线换入应成功");

    let dead_raw = OwnedBitmap::new(unsafe { CreateCompatibleBitmap(dc.0, 1, 1) })
        .expect("测试环境 GDI 不可用")
        .into_raw();
    unsafe {
        let _ = DeleteObject(dead_raw.into());
    }

    // SAFETY: dc.0 有效；new_bitmap 为有效独占对象；dead_raw 是刚被删除的失效句柄，
    // 正是本用例要注入的失败源。
    let result = unsafe { swap_dpi_objects(dc.0, new_bitmap.0.into(), dead_raw.into()) };
    assert!(result.is_err(), "失效句柄必须让第二次交换失败");

    // SAFETY: dc.0 有效，GetCurrentObject 为查询型调用。
    let selected = unsafe { GetCurrentObject(dc.0, OBJ_BITMAP) };
    assert_eq!(selected.0, old_bitmap.0.0);

    // SAFETY: dc.0 有效；stock 是上面换出的原选中对象，仍然有效。
    assert!(!unsafe { SelectObject(dc.0, stock) }.is_invalid());
}

#[test]
fn ext_text_out_matches_draw_text_pixels_across_dpi() {
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateDIBSection, DIB_RGB_COLORS, DT_NOPREFIX,
        DT_SINGLELINE, DT_VCENTER, DrawTextW,
    };

    let samples = [
        "CPU:",
        "MEM:",
        "0%",
        "5%",
        "100%",
        "0 B/s",
        "1023 KB/s",
        "1023 MB/s",
        "4 GB/s",
        "↑",
        "↓",
    ];

    for dpi in [96u32, 120, 144, 168, 192, 240, 288, 384] {
        let width = dpi_scaled(DISPLAY_WIDTH, dpi);
        let height = dpi_scaled(DISPLAY_HEIGHT, dpi);
        let font_size = dpi_scaled(FONT_BASE_SIZE, dpi);

        let dc = OwnedDc::new(unsafe { CreateCompatibleDC(None) }).expect("测试环境 GDI 不可用");
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        // SAFETY: bmi 为合法的 32bpp 顶朝下 DIB 描述；bits 由 API 写出且生命周期覆盖本用例。
        let dib = unsafe { CreateDIBSection(Some(dc.0), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) }
            .expect("测试环境无法创建 DIB 位图");
        assert!(!bits.is_null(), "CreateDIBSection 未返回像素指针");
        // SAFETY: dc.0 有效；dib 未被任何 DC 选中。
        let old_bitmap = unsafe { SelectObject(dc.0, dib.into()) };
        assert!(!old_bitmap.is_invalid(), "无法选入 DIB 位图");
        let font = OwnedFont::new(create_font(font_size)).expect("测试环境 GDI 不可用");
        // SAFETY: dc.0 有效；font.0 未被任何 DC 选中。
        let old_font = unsafe { SelectObject(dc.0, font.0.into()) };
        assert!(!old_font.is_invalid(), "无法选入字体");
        let brush = OwnedBrush::new(unsafe { CreateSolidBrush(COLORREF(COLOR_KEY)) })
            .expect("测试环境 GDI 不可用");
        // SAFETY: dc.0 有效，设置绘制属性为同步调用。
        unsafe {
            let _ = SetBkMode(dc.0, TRANSPARENT);
            let _ = SetTextColor(dc.0, COLORREF(0x00FFFFFF));
        }

        let layout = Layout::measure(dc.0, width, height);
        let full = RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        let clear = || {
            // SAFETY: dc.0 有效；full 与 brush 在本用例内有效。
            unsafe {
                let _ = FillRect(dc.0, &full, brush.0);
            }
        };
        let snapshot = || -> Vec<u8> {
            // SAFETY: bits 指向 width*height*4 字节的 DIB 像素区，生命周期覆盖本用例。
            unsafe {
                std::slice::from_raw_parts(bits as *const u8, (width * height * 4) as usize)
                    .to_vec()
            }
        };

        let cases = [
            (
                RECT {
                    left: layout.cpu_label_left,
                    top: 0,
                    right: layout.label_right + 1,
                    bottom: layout.half_height,
                },
                DT_LEFT,
                layout.top_text_y,
            ),
            (
                RECT {
                    left: layout.mem_label_left,
                    top: layout.half_height,
                    right: layout.label_right + 1,
                    bottom: height,
                },
                DT_LEFT,
                layout.bottom_text_y,
            ),
            (
                RECT {
                    left: layout.value_left,
                    top: 0,
                    right: layout.value_right + 1,
                    bottom: layout.half_height,
                },
                DT_RIGHT,
                layout.top_text_y,
            ),
            (
                RECT {
                    left: layout.value_left,
                    top: layout.half_height,
                    right: layout.value_right + 1,
                    bottom: height,
                },
                DT_RIGHT,
                layout.bottom_text_y,
            ),
            (
                RECT {
                    left: layout.arrow_right,
                    top: 0,
                    right: layout.speed_right,
                    bottom: layout.half_height,
                },
                DT_RIGHT,
                layout.top_text_y,
            ),
            (
                RECT {
                    left: layout.arrow_left,
                    top: layout.half_height,
                    right: layout.arrow_right,
                    bottom: height,
                },
                DT_LEFT,
                layout.bottom_text_y,
            ),
        ];

        let mut wide: Vec<u16> = Vec::with_capacity(32);
        for sample in samples {
            wide.clear();
            wide.extend(sample.encode_utf16());
            for (rect, align, text_y) in cases {
                clear();
                draw_text(dc.0, &wide, &rect, align, text_y);
                let new_pixels = snapshot();

                clear();
                let mut legacy = wide.clone();
                legacy.push(0);
                let len = legacy.len() - 1;
                let mut rc = rect;
                // SAFETY: dc.0 有效；legacy 缓冲与 rc 在同步调用期间有效。
                unsafe {
                    let _ = DrawTextW(
                        dc.0,
                        &mut legacy[..len],
                        &mut rc,
                        DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | align,
                    );
                }
                let legacy_pixels = snapshot();

                assert_eq!(
                    new_pixels, legacy_pixels,
                    "dpi={dpi} sample={sample:?} align={} rect=({},{},{},{}) 与 DrawTextW 像素不一致",
                    align.0, rect.left, rect.top, rect.right, rect.bottom
                );
            }
        }

        // SAFETY: 还原选入对象后再释放独占位图/字体/DC，与 Drop 释放序一致。
        unsafe {
            let _ = SelectObject(dc.0, old_font);
            let _ = SelectObject(dc.0, old_bitmap);
            let _ = DeleteObject(dib.into());
        }
    }
}
