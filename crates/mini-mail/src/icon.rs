//! 应用图标：直接复用编译期内嵌的 `resources/icon.ico`（透明底品牌图标，与 Windows 可执行文件、
//! 安装器、macOS/Linux 打包图标保持同源），未读时在右上角叠加带透明镂空隔离环的抗锯齿红点，
//! 供窗口标题栏、任务栏、系统托盘与演示徽标使用。

use cpui::Bitmap;

/// 多尺寸 PNG-in-ICO（16/32/48/64/128/256），由 `scripts/generate-icons.mjs` 从 `resources/icon.png` 生成。
const ICON_ICO: &[u8] = include_bytes!("../../../resources/icon.ico");

/// 返回 `size` × `size` 的应用图标。`dot` 为真时右上角叠加未读提示红点（托盘里表示有未读）。
pub fn app_icon(size: u32, dot: bool) -> Bitmap {
    if size == 0 {
        return Bitmap::from_rgba(0, 0, Vec::new()).expect("空图标尺寸合法");
    }

    let base = decode_best_size(size);
    let (src_w, src_h) = base.size();
    debug_assert_eq!(src_w, src_h);

    if src_w == size && !dot {
        return base;
    }

    let mut rgba = if src_w == size {
        base.rgba().to_vec()
    } else {
        resize_premul(base.rgba(), src_w, size)
    };

    if dot {
        overlay_unread_dot(&mut rgba, size);
    }

    Bitmap::from_rgba(size, size, rgba).expect("图标尺寸与像素数一致")
}

/// 从内嵌 ICO 目录中选出最合适的 PNG 帧：优先精确命中，其次选不小于目标尺寸的最小帧，否则取最大帧。
fn decode_best_size(target: u32) -> Bitmap {
    let entries = parse_ico_entries(ICON_ICO);
    let selected = entries
        .iter()
        .find(|&&(sz, _)| sz == target)
        .or_else(|| {
            entries
                .iter()
                .filter(|&&(sz, _)| sz > target)
                .min_by_key(|&&(sz, _)| sz)
        })
        .or_else(|| entries.iter().max_by_key(|&&(sz, _)| sz))
        .expect("内嵌 resources/icon.ico 至少包含一帧图标");

    Bitmap::from_png(selected.1).expect("内嵌 resources/icon.ico 中的 PNG 帧有效")
}

fn parse_ico_entries(ico: &[u8]) -> Vec<(u32, &[u8])> {
    assert!(ico.len() >= 6, "ICO 文件头不完整");
    let count = usize::from(u16::from_le_bytes([ico[4], ico[5]]));
    let mut entries = Vec::with_capacity(count);
    for i in 0..count {
        let dir = 6 + i * 16;
        assert!(dir + 16 <= ico.len(), "ICO 目录项越界");
        let raw_w = ico[dir];
        let size = if raw_w == 0 { 256 } else { u32::from(raw_w) };
        let len =
            u32::from_le_bytes([ico[dir + 8], ico[dir + 9], ico[dir + 10], ico[dir + 11]]) as usize;
        let offset =
            u32::from_le_bytes([ico[dir + 12], ico[dir + 13], ico[dir + 14], ico[dir + 15]])
                as usize;
        assert!(offset + len <= ico.len(), "ICO 图像数据越界");
        entries.push((size, &ico[offset..offset + len]));
    }
    entries
}

/// 预乘 Alpha 可分离三角滤波缩放，用于非预设尺寸（如 40×40 演示徽标），避免透明圆角边缘出现黑边。
fn resize_premul(src: &[u8], src_size: u32, dst_size: u32) -> Vec<u8> {
    let s = src_size as usize;
    let d = dst_size as usize;
    let scale = src_size as f32 / dst_size as f32;
    let radius = scale.max(1.0);

    let mut premul = vec![0.0_f32; s * s * 4];
    for i in 0..(s * s) {
        let o = i * 4;
        let a = f32::from(src[o + 3]) / 255.0;
        premul[o] = f32::from(src[o]) * a;
        premul[o + 1] = f32::from(src[o + 1]) * a;
        premul[o + 2] = f32::from(src[o + 2]) * a;
        premul[o + 3] = a;
    }

    let mut horiz = vec![0.0_f32; d * s * 4];
    for y in 0..s {
        for dx in 0..d {
            let center = (dx as f32 + 0.5) * scale - 0.5;
            let start = (center - radius).floor().max(0.0) as usize;
            let end = ((center + radius).ceil() as usize).min(s - 1);
            let (mut r, mut g, mut b, mut a, mut w_sum) = (0.0_f32, 0.0, 0.0, 0.0, 0.0);
            for sx in start..=end {
                let w = (1.0 - (sx as f32 - center).abs() / radius).max(0.0);
                if w > 0.0 {
                    let so = (y * s + sx) * 4;
                    r += premul[so] * w;
                    g += premul[so + 1] * w;
                    b += premul[so + 2] * w;
                    a += premul[so + 3] * w;
                    w_sum += w;
                }
            }
            let doff = (y * d + dx) * 4;
            if w_sum > 0.0 {
                let inv = 1.0 / w_sum;
                horiz[doff] = r * inv;
                horiz[doff + 1] = g * inv;
                horiz[doff + 2] = b * inv;
                horiz[doff + 3] = a * inv;
            }
        }
    }

    let mut out = vec![0_u8; d * d * 4];
    for dy in 0..d {
        let center = (dy as f32 + 0.5) * scale - 0.5;
        let start = (center - radius).floor().max(0.0) as usize;
        let end = ((center + radius).ceil() as usize).min(s - 1);
        for x in 0..d {
            let (mut r, mut g, mut b, mut a, mut w_sum) = (0.0_f32, 0.0, 0.0, 0.0, 0.0);
            for sy in start..=end {
                let w = (1.0 - (sy as f32 - center).abs() / radius).max(0.0);
                if w > 0.0 {
                    let ho = (sy * d + x) * 4;
                    r += horiz[ho] * w;
                    g += horiz[ho + 1] * w;
                    b += horiz[ho + 2] * w;
                    a += horiz[ho + 3] * w;
                    w_sum += w;
                }
            }
            let oo = (dy * d + x) * 4;
            if w_sum > 0.0 {
                let inv = 1.0 / w_sum;
                let ca = (a * inv).clamp(0.0, 1.0);
                let alpha_byte = (ca * 255.0).round().clamp(0.0, 255.0) as u8;
                if alpha_byte > 0 {
                    out[oo] = (r * inv / ca).round().clamp(0.0, 255.0) as u8;
                    out[oo + 1] = (g * inv / ca).round().clamp(0.0, 255.0) as u8;
                    out[oo + 2] = (b * inv / ca).round().clamp(0.0, 255.0) as u8;
                    out[oo + 3] = alpha_byte;
                }
            }
        }
    }

    out
}

/// 右上角绘制 4×4 超采样抗锯齿未读红点与透明镂空隔离环，与下方透明底图标及青色 mini 徽章清晰分层，
/// 在深浅色系统托盘背景下均不引入黑边。
fn overlay_unread_dot(rgba: &mut [u8], size: u32) {
    let s = size as f32;
    let cx = 0.78 * s;
    let cy = 0.22 * s;
    let r_dot = 0.175 * s;
    let r_ring = 0.23 * s;

    let x_min = (cx - r_ring - 1.5).floor().max(0.0) as u32;
    let x_max = (cx + r_ring + 1.5).ceil().min(s - 1.0) as u32;
    let y_min = (cy - r_ring - 1.5).floor().max(0.0) as u32;
    let y_max = (cy + r_ring + 1.5).ceil().min(s - 1.0) as u32;

    const SAMPLES: u32 = 4;
    let total = (SAMPLES * SAMPLES) as f32;
    let inv_samples = 1.0 / SAMPLES as f32;

    for y in y_min..=y_max {
        for x in x_min..=x_max {
            let dist = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
            if dist > r_ring + 1.5 {
                continue;
            }
            let o = ((y * size + x) * 4) as usize;
            let base_r = f32::from(rgba[o]);
            let base_g = f32::from(rgba[o + 1]);
            let base_b = f32::from(rgba[o + 2]);
            let base_a = f32::from(rgba[o + 3]) / 255.0;

            let (mut r_sum, mut g_sum, mut b_sum, mut a_sum) = (0.0_f32, 0.0, 0.0, 0.0);
            for sy in 0..SAMPLES {
                let py = y as f32 + (sy as f32 + 0.5) * inv_samples;
                for sx in 0..SAMPLES {
                    let px = x as f32 + (sx as f32 + 0.5) * inv_samples;
                    let dx = px - cx;
                    let dy = py - cy;
                    let d = (dx * dx + dy * dy).sqrt();
                    let (sr, sg, sb, sa) = if d <= r_dot {
                        // 左上微高光到右下饱和珊瑚红，呼应图标整体光泽质感
                        let t = (((dx + dy) / (2.0 * r_dot)) * 0.5 + 0.5).clamp(0.0, 1.0);
                        (
                            255.0 * (1.0 - t) + 220.0 * t,
                            86.0 * (1.0 - t) + 38.0 * t,
                            86.0 * (1.0 - t) + 46.0 * t,
                            1.0,
                        )
                    } else if d <= r_ring {
                        // 透明镂空隔离环：露出系统托盘背景，不残留黑圈
                        (0.0, 0.0, 0.0, 0.0)
                    } else {
                        (base_r, base_g, base_b, base_a)
                    };
                    r_sum += sr * sa;
                    g_sum += sg * sa;
                    b_sum += sb * sa;
                    a_sum += sa;
                }
            }

            let alpha_byte = ((a_sum / total) * 255.0).round().clamp(0.0, 255.0) as u8;
            if alpha_byte == 0 || a_sum <= 1e-6 {
                rgba[o] = 0;
                rgba[o + 1] = 0;
                rgba[o + 2] = 0;
                rgba[o + 3] = 0;
            } else {
                rgba[o] = (r_sum / a_sum).round().clamp(0.0, 255.0) as u8;
                rgba[o + 1] = (g_sum / a_sum).round().clamp(0.0, 255.0) as u8;
                rgba[o + 2] = (b_sum / a_sum).round().clamp(0.0, 255.0) as u8;
                rgba[o + 3] = alpha_byte;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_ico_contains_all_expected_sizes() {
        let entries = parse_ico_entries(ICON_ICO);
        let sizes: Vec<u32> = entries.iter().map(|&(sz, _)| sz).collect();
        assert_eq!(sizes, vec![16, 32, 48, 64, 128, 256]);
        for (sz, png) in entries {
            let bmp = Bitmap::from_png(png).expect("内嵌 PNG 应可正常解码");
            assert_eq!(bmp.size(), (sz, sz));
        }
    }

    #[test]
    fn app_icon_exact_and_resized_dimensions() {
        for size in [16, 32, 40, 64] {
            let bmp = app_icon(size, false);
            assert_eq!(bmp.size(), (size, size));
            let px = bmp.rgba();
            let s = size as usize;
            // 透明底无深色底板：四角以及顶部/底部留白均应完全透明，中心信封完全不透明
            for (label, x, y) in [
                ("左上角", 0, 0),
                ("右上角", s - 1, 0),
                ("左下角", 0, s - 1),
                ("右下角", s - 1, s - 1),
                ("顶部留白", s / 2, 0),
                ("底部留白", s / 2, s - 1),
            ] {
                let o = (y * s + x) * 4;
                assert_eq!(
                    px[o + 3],
                    0,
                    "size={size} {label} ({x},{y}) 应完全透明，实际 RGBA={:?}",
                    &px[o..o + 4]
                );
            }
            let mid = ((size / 2) * size + (size / 2)) as usize * 4;
            assert_eq!(px[mid + 3], 255, "size={size} 中心应不透明");
        }
    }

    #[test]
    fn unread_dot_adds_red_badge_at_top_right() {
        let plain = app_icon(32, false);
        let unread = app_icon(32, true);
        assert_eq!(unread.size(), (32, 32));
        assert_ne!(plain, unread);

        let x = (0.78_f32 * 32.0) as usize;
        let y = (0.22_f32 * 32.0) as usize;
        let o = (y * 32 + x) * 4;
        let px = unread.rgba();
        assert!(px[o] > 200, "未读红点 R 通道应足够亮，实际 {}", px[o]);
        assert!(
            px[o] > px[o + 1].saturating_add(100) && px[o] > px[o + 2].saturating_add(100),
            "未读红点应呈明显红色，实际 RGBA={:?}",
            &px[o..o + 4]
        );
        assert_eq!(px[o + 3], 255);

        // 隔离环应为透明镂空，不在透明背景区绘制不透明黑环
        let ring_x = (0.78_f32 * 32.0 - 0.205_f32 * 32.0) as usize;
        let ring_y = (0.22_f32 * 32.0) as usize;
        let ro = (ring_y * 32 + ring_x) * 4;
        assert!(
            px[ro + 3] < 64,
            "未读红点隔离环应为透明镂空，实际 RGBA={:?}",
            &px[ro..ro + 4]
        );
    }
}
