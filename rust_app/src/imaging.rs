use crate::config::{paper_spec, AppConfig, CARD_H_MM, CARD_RATIO, CARD_W_MM, OUT_H, OUT_W, PRINT_DPI};
use image::{imageops, ImageBuffer, Rgb, RgbImage};
use std::io::Cursor;
use std::path::Path;

pub fn compute_sheet_metrics(interval_mm: f32, paper_size: &str) -> (f32, f32, f32) {
    let spec = paper_spec(paper_size);
    let gap = interval_mm.clamp(0.0, 14.0);
    let total_w = (spec.cols as f32) * CARD_W_MM + ((spec.cols - 1) as f32) * gap;
    let total_h = (spec.rows as f32) * CARD_H_MM + ((spec.rows - 1) as f32) * gap;
    let margin_x = ((spec.w_mm - total_w) / 2.0).max(0.0);
    let margin_y = ((spec.h_mm - total_h) / 2.0).max(0.0);
    (gap, margin_x, margin_y)
}

/// Rotate image by arbitrary angle in degrees (positive = counter-clockwise, matching PIL.Image.rotate),
/// expanding canvas with clean white background (255, 255, 255).
pub fn rotate_image_white_bg(src: &RgbImage, deg_ccw: f32) -> RgbImage {
    let norm = ((deg_ccw % 360.0) + 360.0) % 360.0;
    if norm.abs() < 0.01 || (norm - 360.0).abs() < 0.01 {
        return src.clone();
    }
    if (norm - 90.0).abs() < 0.01 {
        return imageops::rotate270(src); // PIL rotate(90) is 90 CCW = imageops::rotate270
    }
    if (norm - 180.0).abs() < 0.01 {
        return imageops::rotate180(src);
    }
    if (norm - 270.0).abs() < 0.01 {
        return imageops::rotate90(src);
    }

    let (w, h) = (src.width() as f32, src.height() as f32);
    let rad = deg_ccw.to_radians();
    let cos_a = rad.cos();
    let sin_a = rad.sin();

    let new_w = ((w * cos_a.abs()) + (h * sin_a.abs())).ceil().max(1.0) as u32;
    let new_h = ((w * sin_a.abs()) + (h * cos_a.abs())).ceil().max(1.0) as u32;

    let cx_src = (w - 1.0) * 0.5;
    let cy_src = (h - 1.0) * 0.5;
    let cx_dst = (new_w as f32 - 1.0) * 0.5;
    let cy_dst = (new_h as f32 - 1.0) * 0.5;

    let mut dst: RgbImage = ImageBuffer::from_pixel(new_w, new_h, Rgb([255, 255, 255]));
    let sw = src.width() as i32;
    let sh = src.height() as i32;

    for y in 0..new_h {
        let dy = y as f32 - cy_dst;
        for x in 0..new_w {
            let dx = x as f32 - cx_dst;
            // Inverse mapping for CCW rotation in screen coords (Y down):
            // x_src = dx * cos - dy * sin + cx_src
            // y_src = dx * sin + dy * cos + cy_src
            let sx = dx * cos_a - dy * sin_a + cx_src;
            let sy = dx * sin_a + dy * cos_a + cy_src;

            let x0 = sx.floor() as i32;
            let y0 = sy.floor() as i32;
            if x0 < 0 || y0 < 0 || x0 >= sw - 1 || y0 >= sh - 1 {
                if x0 >= 0 && y0 >= 0 && x0 < sw && y0 < sh {
                    dst.put_pixel(x, y, *src.get_pixel(x0 as u32, y0 as u32));
                }
                continue;
            }
            let fx = sx - x0 as f32;
            let fy = sy - y0 as f32;
            let p00 = src.get_pixel(x0 as u32, y0 as u32).0;
            let p10 = src.get_pixel((x0 + 1) as u32, y0 as u32).0;
            let p01 = src.get_pixel(x0 as u32, (y0 + 1) as u32).0;
            let p11 = src.get_pixel((x0 + 1) as u32, (y0 + 1) as u32).0;

            let mut out = [255u8; 3];
            for c in 0..3 {
                let top = p00[c] as f32 * (1.0 - fx) + p10[c] as f32 * fx;
                let bot = p01[c] as f32 * (1.0 - fx) + p11[c] as f32 * fx;
                out[c] = (top * (1.0 - fy) + bot * fy).round().clamp(0.0, 255.0) as u8;
            }
            dst.put_pixel(x, y, Rgb(out));
        }
    }
    dst
}

pub fn extract_crop_white_bg(
    rot_img: &RgbImage,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    out_w: u32,
    out_h: u32,
) -> RgbImage {
    let src_w = (x1 - x0).max(1.0);
    let src_h = (y1 - y0).max(1.0);
    let mut out: RgbImage = ImageBuffer::from_pixel(out_w, out_h, Rgb([255, 255, 255]));

    let ix0 = (x0.floor() as i32).max(0) as u32;
    let iy0 = (y0.floor() as i32).max(0) as u32;
    let ix1 = (x1.ceil() as i32).min(rot_img.width() as i32).max(0) as u32;
    let iy1 = (y1.ceil() as i32).min(rot_img.height() as i32).max(0) as u32;

    if ix1 <= ix0 || iy1 <= iy0 {
        return out;
    }

    let patch = imageops::crop_imm(rot_img, ix0, iy0, ix1 - ix0, iy1 - iy0).to_image();
    let scale_x = out_w as f32 / src_w;
    let scale_y = out_h as f32 / src_h;

    let dst_x0 = ((ix0 as f32 - x0) * scale_x).round() as i64;
    let dst_y0 = ((iy0 as f32 - y0) * scale_y).round() as i64;
    let dst_w = (((ix1 - ix0) as f32 * scale_x).round() as u32).max(1);
    let dst_h = (((iy1 - iy0) as f32 * scale_y).round() as u32).max(1);

    let resized = imageops::resize(&patch, dst_w, dst_h, imageops::FilterType::Lanczos3);
    imageops::replace(&mut out, &resized, dst_x0, dst_y0);
    out
}

pub fn auto_center_crop(img: &RgbImage) -> RgbImage {
    let (w, h) = (img.width() as f32, img.height().max(1) as f32);
    let src_ratio = w / h;
    let (sx, sy, sw, sh) = if src_ratio > CARD_RATIO {
        let sw = h * CARD_RATIO;
        ((w - sw) / 2.0, 0.0, sw, h)
    } else {
        let sh = w / CARD_RATIO;
        (0.0, (h - sh) / 2.0, w, sh)
    };
    extract_crop_white_bg(img, sx, sy, sx + sw, sy + sh, OUT_W, OUT_H)
}

#[derive(Debug, Clone, Copy)]
pub struct DetectedCard {
    /// Sudut rotasi CCW (derajat) untuk meluruskan kartu (cocok langsung dgn fine_rot & rotate_image_white_bg).
    pub angle_deg: f32,
    /// Offset pusat kartu relatif terhadap pusat gambar (dalam piksel gambar input setelah rotasi fine_rot).
    pub offset_x: f32,
    pub offset_y: f32,
    /// Ukuran lebar & tinggi kartu terdeteksi (dalam piksel gambar input).
    pub card_w: f32,
    pub card_h: f32,
    pub detected: bool,
}

/// Auto-deteksi tepi kartu & sudut kemiringan (±6°) secara cepat (~10 ms) pada gambar scan flatbed.
/// Input `img` diasumsikan sudah dalam orientasi landscape (setelah rotasi 90° jika scan portrait).
pub fn detect_card_bounds_and_angle(
    img: &RgbImage,
    dpi: f32,
    hint_x_mm: f32,
    hint_y_mm: f32,
) -> DetectedCard {
    let w_full = img.width() as f32;
    let h_full = img.height() as f32;
    let px_per_mm = dpi.max(72.0) / 25.4;
    let fallback_w = CARD_W_MM * px_per_mm;
    let fallback_h = CARD_H_MM * px_per_mm;
    let fallback = DetectedCard {
        angle_deg: 0.0,
        offset_x: (hint_x_mm * px_per_mm + fallback_w * 0.5) - w_full * 0.5,
        offset_y: (hint_y_mm * px_per_mm + fallback_h * 0.5) - h_full * 0.5,
        card_w: fallback_w,
        card_h: fallback_h,
        detected: false,
    };

    if w_full < fallback_w * 0.75 || h_full < fallback_h * 0.75 {
        return fallback;
    }

    // 1. Downsample ke ~100 DPI untuk komputasi super cepat (<10 ms)
    let target_dpi = 100.0_f32.min(dpi.max(72.0));
    let ds_scale = target_dpi / dpi.max(72.0);
    let dw = ((w_full * ds_scale).round() as u32).clamp(64, 520);
    let dh = ((h_full * ds_scale).round() as u32).clamp(48, 520);
    let small = imageops::resize(img, dw, dh, imageops::FilterType::Triangle);

    let mut gray = vec![0.0_f32; (dw * dh) as usize];
    for y in 0..dh {
        for x in 0..dw {
            let p = small.get_pixel(x, y).0;
            gray[(y * dw + x) as usize] = 0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32;
        }
    }

    // 2. Kumpulkan piksel tepi horizontal & vertikal kuat untuk estimasi kemiringan
    let cx_ds = dw as f32 * 0.5;
    let cy_ds = dh as f32 * 0.5;
    let mut h_pts: Vec<(f32, f32, f32)> = Vec::new();
    let mut v_pts: Vec<(f32, f32, f32)> = Vec::new();
    let margin = 4u32;
    if dw <= margin * 2 + 4 || dh <= margin * 2 + 4 {
        return fallback;
    }

    for y in margin..(dh - margin) {
        let row = (y * dw) as usize;
        let up = ((y - 1) * dw) as usize;
        let dn = ((y + 1) * dw) as usize;
        for x in margin..(dw - margin) {
            let xi = x as usize;
            let gx = (gray[row + xi + 1] - gray[row + xi - 1]).abs();
            let gy = (gray[dn + xi] - gray[up + xi]).abs();
            if gy > 22.0 && gy > gx * 2.2 {
                h_pts.push((x as f32 - cx_ds, y as f32 - cy_ds, gy));
            } else if gx > 22.0 && gx > gy * 2.2 {
                v_pts.push((x as f32 - cx_ds, y as f32 - cy_ds, gx));
            }
        }
    }

    let score_angle = |deg: f32| -> f64 {
        let rad = deg.to_radians();
        let (cos_a, sin_a) = (rad.cos(), rad.sin());
        let h_bins = (dh as usize) + 64;
        let v_bins = (dw as usize) + 64;
        let mut h_hist = vec![0.0_f64; h_bins];
        let mut v_hist = vec![0.0_f64; v_bins];
        let h_off = (h_bins as f32) * 0.5;
        let v_off = (v_bins as f32) * 0.5;
        for &(vx, vy, w) in &h_pts {
            let y_proj = -vx * sin_a + vy * cos_a + h_off;
            let b = y_proj.round() as isize;
            if b >= 0 && (b as usize) < h_bins {
                h_hist[b as usize] += w as f64;
            }
        }
        for &(vx, vy, w) in &v_pts {
            let x_proj = vx * cos_a + vy * sin_a + v_off;
            let b = x_proj.round() as isize;
            if b >= 0 && (b as usize) < v_bins {
                v_hist[b as usize] += w as f64;
            }
        }
        let s_h: f64 = h_hist.iter().map(|v| v * v).sum();
        let s_v: f64 = v_hist.iter().map(|v| v * v).sum();
        s_h + s_v
    };

    let mut best_deg = 0.0_f32;
    if h_pts.len() + v_pts.len() > 80 {
        let zero_score = score_angle(0.0);
        let mut best_score = zero_score;
        let mut coarse_best = 0.0_f32;
        for step in -15..=15 {
            let d = (step as f32) * 0.4;
            let sc = score_angle(d);
            if sc > best_score {
                best_score = sc;
                coarse_best = d;
            }
        }
        let mut fine_best = coarse_best;
        for step in -5..=5 {
            let d = (coarse_best + (step as f32) * 0.1).clamp(-6.0, 6.0);
            let sc = score_angle(d);
            if sc > best_score {
                best_score = sc;
                fine_best = d;
            }
        }
        if best_score > zero_score * 1.04 {
            best_deg = (fine_best * 10.0).round() / 10.0;
        }
    }

    // 3. Putar gambar kecil sebesar best_deg lalu cari pasangan tepi kartu (kiri-kanan & atas-bawah)
    let rot_small = if best_deg.abs() > 0.05 {
        rotate_image_white_bg(&small, best_deg)
    } else {
        small
    };
    let (rw, rh) = (rot_small.width(), rot_small.height());
    let mut rgray = vec![0.0_f32; (rw * rh) as usize];
    for y in 0..rh {
        for x in 0..rw {
            let p = rot_small.get_pixel(x, y).0;
            rgray[(y * rw + x) as usize] = 0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32;
        }
    }

    let mut row_edge = vec![0.0_f32; rh as usize];
    let mut col_edge = vec![0.0_f32; rw as usize];
    for y in 2..(rh.saturating_sub(2)) {
        let row = (y * rw) as usize;
        let up = ((y - 1) * rw) as usize;
        let dn = ((y + 1) * rw) as usize;
        let mut rsum = 0.0_f32;
        for x in 2..(rw.saturating_sub(2)) {
            let xi = x as usize;
            let gx = (rgray[row + xi + 1] - rgray[row + xi - 1]).abs();
            let gy = (rgray[dn + xi] - rgray[up + xi]).abs();
            if gy > 14.0 { rsum += gy.min(90.0); }
            if gx > 14.0 { col_edge[xi] += gx.min(90.0); }
        }
        row_edge[y as usize] = rsum;
    }

    let smooth1d = |v: &[f32]| -> Vec<f32> {
        let n = v.len();
        let mut o = vec![0.0_f32; n];
        for i in 1..(n.saturating_sub(1)) {
            o[i] = 0.25 * v[i - 1] + 0.5 * v[i] + 0.25 * v[i + 1];
        }
        o
    };
    let row_s = smooth1d(&row_edge);
    let col_s = smooth1d(&col_edge);

    let exp_w = fallback_w * (dw as f32 / w_full);
    let exp_h = fallback_h * (dh as f32 / h_full);
    let hint_x_ds = (hint_x_mm * px_per_mm) * (dw as f32 / w_full);
    let hint_y_ds = (hint_y_mm * px_per_mm) * (dh as f32 / h_full);

    let find_best_pair = |prof: &[f32], exp_len: f32, hint_start: f32| -> Option<(f32, f32)> {
        let n = prof.len();
        if n < 20 { return None; }
        let avg: f32 = prof.iter().sum::<f32>() / (n as f32);
        let min_l = ((exp_len * 0.90).round() as usize).max(16);
        let max_l = ((exp_len * 1.08).round() as usize).min(n.saturating_sub(4));
        if min_l >= max_l { return None; }

        let mut best_sc = 0.0_f32;
        let mut best_pair = (0usize, 0usize);
        for a in 2..(n.saturating_sub(min_l + 2)) {
            let b_min = a + min_l;
            let b_max = (a + max_l).min(n - 2);
            for b in b_min..=b_max {
                let len = (b - a) as f32;
                let size_err = ((len - exp_len) / exp_len).abs();
                let size_w = 1.0 - size_err * 1.5;
                let pos_dist = ((a as f32 - hint_start).abs() / exp_len).min(1.0);
                let pos_w = 1.0 - pos_dist * 0.22;
                let sc = (prof[a] + prof[b]) * size_w * pos_w;
                if sc > best_sc {
                    best_sc = sc;
                    best_pair = (a, b);
                }
            }
        }
        if best_sc > avg * 3.2 && best_pair.1 > best_pair.0 {
            Some((best_pair.0 as f32, best_pair.1 as f32))
        } else {
            None
        }
    };

    let scale_x_back = w_full / (dw as f32);
    let scale_y_back = h_full / (dh as f32);
    let pair_x = find_best_pair(&col_s, exp_w, hint_x_ds);
    let pair_y = find_best_pair(&row_s, exp_h, hint_y_ds);

    match (pair_x, pair_y) {
        (Some((lx, rx)), Some((ty, by))) => {
            let cx_rot = (lx + rx) * 0.5 - (rw as f32) * 0.5;
            let cy_rot = (ty + by) * 0.5 - (rh as f32) * 0.5;
            DetectedCard {
                angle_deg: best_deg,
                offset_x: cx_rot * scale_x_back,
                offset_y: cy_rot * scale_y_back,
                card_w: (rx - lx) * scale_x_back,
                card_h: (by - ty) * scale_y_back,
                detected: true,
            }
        }
        _ => DetectedCard {
            angle_deg: best_deg,
            detected: best_deg.abs() > 0.05,
            ..fallback
        },
    }
}

pub fn auto_corner_crop(
    img: &RgbImage,
    dpi: f32,
    gap_x_mm: f32,
    gap_y_mm: f32,
    is_vertical: bool,
) -> RgbImage {
    let base = if is_vertical { imageops::rotate270(img) } else { img.clone() };
    let (hx, hy) = if is_vertical {
        let px_per_mm = dpi.max(72.0) / 25.4;
        let ry0_mm = (img.width() as f32 / px_per_mm) - (gap_x_mm + CARD_H_MM);
        (gap_y_mm, ry0_mm.max(0.0))
    } else {
        (gap_x_mm, gap_y_mm)
    };
    let det = detect_card_bounds_and_angle(&base, dpi, hx, hy);
    let rot = if det.angle_deg.abs() > 0.05 {
        rotate_image_white_bg(&base, det.angle_deg)
    } else {
        base
    };
    let cx = rot.width() as f32 * 0.5 + det.offset_x;
    let cy = rot.height() as f32 * 0.5 + det.offset_y;
    let hw = det.card_w * 0.5;
    let hh = det.card_h * 0.5;
    if (rot.width() as f32) < det.card_w * 0.75 || (rot.height() as f32) < det.card_h * 0.75 {
        return auto_center_crop(&rot);
    }
    extract_crop_white_bg(&rot, cx - hw, cy - hh, cx + hw, cy + hh, OUT_W, OUT_H)
}

pub struct SplitDualResult {
    pub raw_a: RgbImage,
    pub cropped_a: RgbImage,
    pub angle_a: f32,
    pub raw_b: RgbImage,
    pub cropped_b: RgbImage,
    pub angle_b: f32,
}

/// Pisahkan 2 kartu yang diletakkan berdampingan kiri-kanan di kaca scanner,
/// lalu auto-deteksi tepi & auto-luruskan masing-masing ke Kartu A dan Kartu B.
pub fn split_two_cards_horizontal(
    img: &RgbImage,
    dpi: f32,
    gap_x_mm: f32,
    gap_y_mm: f32,
    is_vertical: bool,
) -> SplitDualResult {
    let w = img.width();
    let h = img.height();
    let px_per_mm = dpi.max(72.0) / 25.4;

    // 1. Cari kolom pemisah terbaik (celah putih paling terang & minim tepi) di area tengah 38%..62%
    let ds_w = w.min(360).max(60);
    let ds_h = ((h as f32) * (ds_w as f32 / w.max(1) as f32)).round().max(30.0) as u32;
    let small = imageops::resize(img, ds_w, ds_h, imageops::FilterType::Triangle);

    let x_start = ((ds_w as f32) * 0.38).round() as u32;
    let x_end = ((ds_w as f32) * 0.62).round().min((ds_w - 2) as f32) as u32;
    let y_start = ((ds_h as f32) * 0.12).round() as u32;
    let y_end = ((ds_h as f32) * 0.88).round().min((ds_h - 1) as f32) as u32;

    let mut best_x_ds = ds_w / 2;
    let mut best_score = f32::NEG_INFINITY;
    for x in x_start..=x_end {
        let mut luma_sum = 0.0_f32;
        let mut dark_cnt = 0.0_f32;
        let mut edge_sum = 0.0_f32;
        let rows = (y_end.saturating_sub(y_start)).max(1) as f32;
        for y in y_start..y_end {
            let p = small.get_pixel(x, y).0;
            let l = 0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32;
            luma_sum += l;
            if l < 215.0 {
                dark_cnt += 1.0;
            }
            if x > 0 && x + 1 < ds_w {
                let pl = small.get_pixel(x - 1, y).0;
                let pr = small.get_pixel(x + 1, y).0;
                let ll = 0.299 * pl[0] as f32 + 0.587 * pl[1] as f32 + 0.114 * pl[2] as f32;
                let lr = 0.299 * pr[0] as f32 + 0.587 * pr[1] as f32 + 0.114 * pr[2] as f32;
                edge_sum += (lr - ll).abs();
            }
        }
        let mean_luma = luma_sum / rows;
        let dark_ratio = dark_cnt / rows;
        let mean_edge = edge_sum / rows;
        let center_bias = 1.0 - (((x as f32) - (ds_w as f32 * 0.5)).abs() / (ds_w as f32 * 0.25)) * 0.06;
        let score = (mean_luma - dark_ratio * 140.0 - mean_edge * 1.4) * center_bias;
        if score > best_score {
            best_score = score;
            best_x_ds = x;
        }
    }

    let split_x = ((best_x_ds as f32) * (w as f32 / ds_w as f32)).round() as u32;
    let pad_px = (3.0 * px_per_mm).round() as u32;

    let left_x1 = (split_x + pad_px).min(w).max(2);
    let right_x0 = split_x.saturating_sub(pad_px).min(w.saturating_sub(2));
    let right_w = w.saturating_sub(right_x0).max(2);

    let raw_a = imageops::crop_imm(img, 0, 0, left_x1, h).to_image();
    let raw_b = imageops::crop_imm(img, right_x0, 0, right_w, h).to_image();

    let crop_one = |half: &RgbImage, hx_mm: f32| -> (RgbImage, f32) {
        let base = if is_vertical { imageops::rotate270(half) } else { half.clone() };
        let (hx, hy) = if is_vertical {
            let ry0_mm = (half.width() as f32 / px_per_mm) - (hx_mm + CARD_H_MM);
            (gap_y_mm, ry0_mm.max(0.0))
        } else {
            (hx_mm, gap_y_mm)
        };
        let det = detect_card_bounds_and_angle(&base, dpi, hx, hy);
        let rot = if det.angle_deg.abs() > 0.05 {
            rotate_image_white_bg(&base, det.angle_deg)
        } else {
            base
        };
        let cx = rot.width() as f32 * 0.5 + det.offset_x;
        let cy = rot.height() as f32 * 0.5 + det.offset_y;
        let hw = det.card_w * 0.5;
        let hh = det.card_h * 0.5;
        let cropped = if (rot.width() as f32) < det.card_w * 0.75 || (rot.height() as f32) < det.card_h * 0.75 {
            auto_center_crop(&rot)
        } else {
            extract_crop_white_bg(&rot, cx - hw, cy - hh, cx + hw, cy + hh, OUT_W, OUT_H)
        };
        (cropped, det.angle_deg)
    };

    let (cropped_a, angle_a) = crop_one(&raw_a, gap_x_mm);
    let (cropped_b, angle_b) = crop_one(&raw_b, 3.0);

    SplitDualResult {
        raw_a,
        cropped_a,
        angle_a,
        raw_b,
        cropped_b,
        angle_b,
    }
}

pub fn apply_card_filter(img: &RgbImage, cfg: &AppConfig, is_back: bool) -> RgbImage {
    if is_back && !cfg.apply_filter_to_back {
        return img.clone();
    }

    let mut out = img.clone();
    let do_gray = cfg.grayscale;
    let preset = cfg.filter_preset.as_str();
    let bright = (cfg.brightness as f32) / 100.0;
    let contrast = (cfg.contrast as f32) / 100.0;

    let is_eco = do_gray && (preset == "eco_text" || preset == "ktp_clean" || preset == "faded");

    // 1. Color-aware grayscale conversion
    let mut sum: f64 = 0.0;
    let count = (out.width() as f64) * (out.height() as f64);

    if do_gray {
        for p in out.pixels_mut() {
            let r = p[0] as f32;
            let g = p[1] as f32;
            let b = p[2] as f32;

            let mut luma = if preset == "ktp_clean" {
                // Tekan pola latar biru/cyan KTP-el ke putih tanpa merusak teks hitam & warna kulit
                let base = 0.22 * r + 0.38 * g + 0.40 * b;
                let cyan_boost = if b > r + 16.0 && g > r + 8.0 {
                    ((b - r) * 0.42).min(42.0)
                } else {
                    0.0
                };
                base + cyan_boost
            } else if preset == "eco_text" {
                // Seimbang untuk KTP, Kartu Nikah, SIM: angkat latar berwarna muda agar hemat tinta
                let base = 0.26 * r + 0.50 * g + 0.24 * b;
                let max_ch = r.max(g).max(b);
                let min_ch = r.min(g).min(b);
                let chroma = max_ch - min_ch;
                // Jika warna latar terang berpola (bukan teks hitam), bantu dorong ke putih
                let tint_lift = if chroma > 18.0 && max_ch > 145.0 {
                    (chroma * 0.28).min(26.0)
                } else {
                    0.0
                };
                base + tint_lift
            } else {
                0.299 * r + 0.587 * g + 0.114 * b
            };

            luma = luma.clamp(0.0, 255.0);
            let u = luma.round() as u8;
            p[0] = u;
            p[1] = u;
            p[2] = u;
            sum += luma as f64;
        }
    } else {
        for p in out.pixels() {
            sum += 0.299 * p[0] as f64 + 0.587 * p[1] as f64 + 0.114 * p[2] as f64;
        }
    }

    let mean = if count > 0.0 { (sum / count) as f32 } else { 128.0 };

    // 2. Tone curve: White-point background whitening (0% ink) + crisp dark text strokes
    if is_eco {
        let (black_pt, white_pt, dark_gamma, light_gamma) = match preset {
            "ktp_clean" => (36.0_f32, 188.0_f32, 1.24_f32, 0.92_f32),
            "faded" => (48.0_f32, 206.0_f32, 1.38_f32, 1.02_f32),
            _ => (30.0_f32, 202.0_f32, 1.20_f32, 0.94_f32), // eco_text
        };
        let adj_white = (white_pt / bright.clamp(0.6, 1.6)).clamp(155.0, 246.0);
        let adj_black = (black_pt * contrast.clamp(0.6, 2.0) / 1.28).clamp(4.0, 90.0);
        let span = (adj_white - adj_black).max(40.0);

        for p in out.pixels_mut() {
            let v = p[0] as f32;
            let mapped = if v >= adj_white {
                // Latar belakang langsung putih murni (255) -> 0% tinta Epson M15140
                255.0
            } else if v <= adj_black {
                // Teks hitam pekat dan tegas
                6.0
            } else {
                let norm = ((v - adj_black) / span).clamp(0.0, 1.0);
                // S-blend: perkuat tinta huruf kecil (dark_gamma > 1) sambil jaga wajah terang tetap natural
                let g = dark_gamma * (1.0 - norm) + light_gamma * norm;
                let curved = norm.powf(g);
                6.0 + curved * 249.0
            };
            let u = mapped.round().clamp(0.0, 255.0) as u8;
            p[0] = u;
            p[1] = u;
            p[2] = u;
        }
    } else if (bright - 1.0).abs() > 0.01 || (contrast - 1.0).abs() > 0.01 {
        for p in out.pixels_mut() {
            for c in 0..3 {
                let mut v = p[c] as f32 * bright;
                v = mean + (v - mean) * contrast;
                p[c] = v.round().clamp(0.0, 255.0) as u8;
            }
        }
    }

    // 3. Precision Unsharp Mask (radius 0.75 + dark-stroke boost untuk huruf kecil 5-6 pt & QR)
    let sharp = (cfg.sharpness as f32) / 100.0;
    if sharp > 1.02 {
        let base_amt = (sharp - 1.0) * 1.35;
        let blurred = imageops::blur(&out, 0.75);
        for (p, b) in out.pixels_mut().zip(blurred.pixels()) {
            for c in 0..3 {
                let orig = p[c] as f32;
                let diff = orig - b[c] as f32;
                let v = if diff < -2.2 {
                    // Tepi gelap huruf: pertegas lebih kuat agar tulisan kecil padat & jelas dibaca
                    orig + (base_amt * 1.35) * diff
                } else if diff > 3.0 {
                    orig + (base_amt * 0.85) * diff
                } else {
                    orig
                };
                // Pastikan area hampir putih tetap 255 murni agar 100% bebas bintik tinta
                let final_v = if is_eco && v >= 244.0 { 255.0 } else { v };
                p[c] = final_v.round().clamp(0.0, 255.0) as u8;
            }
        }
    }

    out
}
pub fn render_page_300dpi(
    page_cards: &[Option<&RgbImage>],
    interval_mm: f32,
    offset_x_mm: f32,
    offset_y_mm: f32,
    paper_size: &str,
    draw_crop_marks: bool,
) -> RgbImage {
    let spec = paper_spec(paper_size);
    let page_w_px = (spec.w_in * PRINT_DPI as f32).round() as u32;
    let page_h_px = (spec.h_in * PRINT_DPI as f32).round() as u32;
    let mut sheet: RgbImage = ImageBuffer::from_pixel(page_w_px, page_h_px, Rgb([255, 255, 255]));

    let (gap, margin_x, margin_y) = compute_sheet_metrics(interval_mm, paper_size);
    let px_per_mm = PRINT_DPI as f32 / 25.4;
    let cw_px = (CARD_W_MM * px_per_mm).round() as u32;
    let ch_px = (CARD_H_MM * px_per_mm).round() as u32;

    for r in 0..spec.rows {
        for c in 0..spec.cols {
            let idx = r * spec.cols + c;
            if let Some(Some(card)) = page_cards.get(idx) {
                let x_mm = margin_x + (c as f32) * (CARD_W_MM + gap) + offset_x_mm;
                let y_mm = margin_y + (r as f32) * (CARD_H_MM + gap) + offset_y_mm;
                let x_px = (x_mm * px_per_mm).round() as i64;
                let y_px = (y_mm * px_per_mm).round() as i64;
                let fit = if card.width() == cw_px && card.height() == ch_px {
                    (*card).clone()
                } else {
                    imageops::resize(*card, cw_px, ch_px, imageops::FilterType::Lanczos3)
                };
                imageops::replace(&mut sheet, &fit, x_px, y_px);
                if draw_crop_marks {
                    let off_mm = if gap < 1.5 { 0.2 } else { (gap * 0.15).clamp(0.4, 0.8) };
                    let len_mm = if gap < 1.5 { 1.5 } else { (gap * 0.32).clamp(1.2, 3.0) };
                    let o = (off_mm * px_per_mm).round().max(1.0) as i64;
                    let l = (len_mm * px_per_mm).round().max(2.0) as i64;
                    let x0 = x_px;
                    let y0 = y_px;
                    let x1 = x_px + cw_px as i64;
                    let y1 = y_px + ch_px as i64;
                    let col = Rgb([90, 90, 90]);
                    for (ax, bx, y) in [
                        (x0 - o - l, x0 - o, y0),
                        (x1 + o, x1 + o + l, y0),
                        (x0 - o - l, x0 - o, y1),
                        (x1 + o, x1 + o + l, y1),
                    ] {
                        for dy in 0..=1 {
                            let yy = y + dy;
                            if yy >= 0 && yy < page_h_px as i64 {
                                for xx in ax.min(bx)..=ax.max(bx) {
                                    if xx >= 0 && xx < page_w_px as i64 {
                                        sheet.put_pixel(xx as u32, yy as u32, col);
                                    }
                                }
                            }
                        }
                    }
                    for (x, ay, by) in [
                        (x0, y0 - o - l, y0 - o),
                        (x1, y0 - o - l, y0 - o),
                        (x0, y1 + o, y1 + o + l),
                        (x1, y1 + o, y1 + o + l),
                    ] {
                        for dx in 0..=1 {
                            let xx = x + dx;
                            if xx >= 0 && xx < page_w_px as i64 {
                                for yy in ay.min(by)..=ay.max(by) {
                                    if yy >= 0 && yy < page_h_px as i64 {
                                        sheet.put_pixel(xx as u32, yy as u32, col);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    sheet
}

/// Pure-Rust minimal multi-page PDF writer embedding each 8.5x13 in page as high-quality JPEG.
pub fn export_pages_pdf(pages: &[RgbImage], dest: &Path, paper_size: &str) -> Result<(), String> {
    if pages.is_empty() {
        return Err("Tidak ada halaman untuk diekspor.".into());
    }

    let spec = paper_spec(paper_size);
    let page_w_pt = spec.w_in * 72.0;
    let page_h_pt = spec.h_in * 72.0;

    let mut pdf = Vec::<u8>::with_capacity(512 * 1024);
    pdf.extend_from_slice(b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n");

    let mut offsets: Vec<usize> = vec![0]; // 1-based object indexing

    let n = pages.len();
    // Object IDs:
    // 1 = Catalog
    // 2 = Pages
    // For each page i (0..n):
    //   page_obj    = 3 + i * 3
    //   img_obj     = 4 + i * 3
    //   content_obj = 5 + i * 3

    // Obj 1: Catalog
    offsets.push(pdf.len());
    pdf.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");

    // Obj 2: Pages
    offsets.push(pdf.len());
    let kids: Vec<String> = (0..n).map(|i| format!("{} 0 R", 3 + i * 3)).collect();
    pdf.extend_from_slice(
        format!(
            "2 0 obj\n<< /Type /Pages /Kids [{}] /Count {} >>\nendobj\n",
            kids.join(" "),
            n
        )
        .as_bytes(),
    );

    for (i, img) in pages.iter().enumerate() {
        let page_id = 3 + i * 3;
        let img_id = 4 + i * 3;
        let content_id = 5 + i * 3;

        // Encode JPEG quality 95
        let mut jpeg_buf = Cursor::new(Vec::new());
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg_buf, 95);
        enc.encode_image(img).map_err(|e| format!("Gagal encode JPEG: {e}"))?;
        let jpeg = jpeg_buf.into_inner();
        let (w, h) = img.dimensions();

        // Page obj
        offsets.push(pdf.len());
        pdf.extend_from_slice(
            format!(
                "{page_id} 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {page_w_pt:.2} {page_h_pt:.2}] /Resources << /XObject << /Im0 {img_id} 0 R >> >> /Contents {content_id} 0 R >>\nendobj\n"
            )
            .as_bytes(),
        );

        // Image XObject
        offsets.push(pdf.len());
        pdf.extend_from_slice(
            format!(
                "{img_id} 0 obj\n<< /Type /XObject /Subtype /Image /Width {w} /Height {h} /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /DCTDecode /Length {} >>\nstream\n",
                jpeg.len()
            )
            .as_bytes(),
        );
        pdf.extend_from_slice(&jpeg);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");

        // Content stream
        let content = format!("q\n{page_w_pt:.2} 0 0 {page_h_pt:.2} 0 0 cm\n/Im0 Do\nQ\n");
        offsets.push(pdf.len());
        pdf.extend_from_slice(
            format!(
                "{content_id} 0 obj\n<< /Length {} >>\nstream\n{content}endstream\nendobj\n",
                content.len()
            )
            .as_bytes(),
        );
    }

    let xref_offset = pdf.len();
    let total_objs = offsets.len();
    pdf.extend_from_slice(format!("xref\n0 {total_objs}\n0000000000 65535 f \n").as_bytes());
    for off in offsets.iter().skip(1) {
        pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {total_objs} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n"
        )
        .as_bytes(),
    );

    std::fs::write(dest, &pdf).map_err(|e| format!("Gagal menulis PDF: {e}"))
}

pub fn rgb_to_egui_color_image(img: &RgbImage) -> egui::ColorImage {
    let size = [img.width() as usize, img.height() as usize];
    egui::ColorImage::from_rgb(size, img.as_raw())
}
