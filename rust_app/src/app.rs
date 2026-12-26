use crate::config::{APP_AUTHOR, APP_VERSION, 
    paper_spec, presets_dir, AppConfig, PresetEntry, CARD_H_MM, CARD_RATIO, CARD_W_MM, OUT_H, OUT_W,
};
use crate::imaging::{
    apply_card_filter, auto_center_crop, auto_corner_crop, detect_card_bounds_and_angle, compute_sheet_metrics, split_two_cards_horizontal,
    export_pages_pdf, extract_crop_white_bg, render_page_300dpi, rgb_to_egui_color_image,
    rotate_image_white_bg,
};
use crate::printer::{get_default_windows_printer, is_virtual_printer, list_windows_printers, open_printer_properties, print_pages_gdi, printer_supports_duplex, PagePrintSpec};
use crate::scanner::{list_all_scanners, scan_flatbed, ScannerInfo};
use egui::{Color32, Pos2, Rect, RichText, Rounding, Stroke, TextureHandle, TextureOptions, Vec2};
use image::RgbImage;
use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrontSlot {
    A,
    B,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreviewTab {
    SideBySide,
    Page1Front,
    Page2Back,
}

#[derive(Debug, Clone, Copy)]
struct ScanMeta {
    dpi: f32,
    gap_x: f32,
    gap_y: f32,
    is_vertical: bool,
}

#[derive(Default)]
struct FrontCardState {
    raw: Option<RgbImage>,
    cropped: Option<RgbImage>,
    filtered: Option<RgbImage>,
    scan_meta: Option<ScanMeta>,
    tex: Option<TextureHandle>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CropTarget {
    Front(FrontSlot),
    DualFront,
    NewPreset,
}

const CROP_CANVAS_W: f32 = 660.0;
const CROP_CANVAS_H: f32 = 420.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum CropDragMode {
    None, MoveImage, MoveBox,
    ResizeNW, ResizeNE, ResizeSW, ResizeSE,
    ResizeN, ResizeS, ResizeW, ResizeE,
}

struct CropModal {
    target: CropTarget,
    title: String,
    src_img: RgbImage,
    rot_steps_90: i32,
    fine_rot: f32,
    zoom: f32,
    pan: Vec2,
    crop_box: Rect,
    drag_mode: CropDragMode,
    scan_meta: Option<ScanMeta>,
    auto_note: Option<String>,
    cached_angle_key: i32,
    rot_img: RgbImage,
    rot_tex: Option<TextureHandle>,
    tex_dirty: bool,
    base_scale: f32,
}

impl CropModal {
    fn new(target: CropTarget, title: String, src: RgbImage, scan_meta: Option<ScanMeta>) -> Self {
        let mut m = Self {
            target,
            title,
            src_img: src.clone(),
            rot_steps_90: 0,
            fine_rot: 0.0,
            zoom: 1.0,
            pan: Vec2::ZERO,
            crop_box: Self::default_crop_box(),
            drag_mode: CropDragMode::None,
            scan_meta,
            auto_note: None,
            cached_angle_key: 0,
            rot_img: src,
            rot_tex: None,
            tex_dirty: true,
            base_scale: 1.0,
        };
        m.recompute_base_scale();
        if let Some(meta) = scan_meta {
            m.init_from_scan(meta);
        } else if target == CropTarget::NewPreset {
            m.fit_full_image_to_box();
        }
        m
    }

    fn crop_box_size() -> (f32, f32) {
        let box_w = 480.0f32;
        (box_w, box_w / CARD_RATIO)
    }

    fn default_crop_box() -> Rect {
        let (bw, bh) = Self::crop_box_size();
        Rect::from_center_size(Pos2::new(CROP_CANVAS_W * 0.5, CROP_CANVAS_H * 0.5), Vec2::new(bw, bh))
    }

    fn fit_full_image_to_box(&mut self) {
        let w = self.rot_img.width().max(1) as f32;
        let h = self.rot_img.height().max(1) as f32;
        let fit = (560.0 / w).min(360.0 / h);
        self.base_scale = fit;
        self.zoom = 1.0;
        self.pan = Vec2::ZERO;
        self.crop_box = Rect::from_center_size(
            Pos2::new(CROP_CANVAS_W * 0.5, CROP_CANVAS_H * 0.5),
            Vec2::new(w * fit, h * fit),
        );
    }

    fn ensure_rotated(&mut self) {
        let key = ((self.rot_steps_90 % 360) + 360) % 360;
        if key != self.cached_angle_key {
            self.rot_img = rotate_image_white_bg(&self.src_img, key as f32);
            self.cached_angle_key = key;
            self.tex_dirty = true;
            self.recompute_base_scale();
        }
    }

    fn recompute_base_scale(&mut self) {
        let (box_w, box_h) = Self::crop_box_size();
        let w = self.rot_img.width().max(1) as f32;
        let h = self.rot_img.height().max(1) as f32;
        self.base_scale = (box_w / w).max(box_h / h);
    }

    fn init_from_scan(&mut self, meta: ScanMeta) {
        if meta.is_vertical {
            self.rot_steps_90 = 90;
            self.ensure_rotated();
        }
        self.run_auto_detect_with_meta(Some(meta));
    }

    fn run_auto_detect(&mut self) {
        self.ensure_rotated();
        let meta = self.scan_meta;
        self.run_auto_detect_with_meta(meta);
    }

    fn run_auto_detect_with_meta(&mut self, meta_opt: Option<ScanMeta>) {
        let (dpi, hx, hy) = if let Some(meta) = meta_opt {
            if meta.is_vertical {
                let px_per_mm = meta.dpi.max(72.0) / 25.4;
                let ry0_mm = (self.src_img.width() as f32 / px_per_mm) - (meta.gap_x + CARD_H_MM);
                (meta.dpi, meta.gap_y, ry0_mm.max(0.0))
            } else {
                (meta.dpi, meta.gap_x, meta.gap_y)
            }
        } else {
            // Estimasi DPI dari lebar gambar jika berasal dari file/paste
            let est_dpi = (self.rot_img.width() as f32 / (CARD_W_MM / 25.4)).clamp(150.0, 600.0);
            (est_dpi, 0.0, 0.0)
        };

        let det = detect_card_bounds_and_angle(&self.rot_img, dpi, hx, hy);
        self.fine_rot = det.angle_deg;
        let (box_w, default_bh) = Self::crop_box_size();
        let scale_target = box_w / det.card_w.max(1.0);
        self.zoom = (scale_target / self.base_scale.max(0.001)).clamp(0.3, 6.0);
        let eff_scale = self.base_scale * self.zoom;
        self.pan.x = -det.offset_x * eff_scale;
        self.pan.y = -det.offset_y * eff_scale;
        let bh = if det.detected {
            (det.card_h * eff_scale).clamp(default_bh * 0.85, default_bh * 1.15)
        } else {
            default_bh
        };
        self.crop_box = Rect::from_center_size(
            Pos2::new(CROP_CANVAS_W * 0.5, CROP_CANVAS_H * 0.5),
            Vec2::new(box_w, bh),
        );
        self.auto_note = if det.detected {
            Some(format!("Auto-pas tepi & luruskan ({:+.1}°)", det.angle_deg))
        } else {
            None
        };
    }

    fn hit_test_mode(&self, p: Pos2) -> CropDragMode {
        let r = self.crop_box;
        let tol = 10.0_f32;
        let nl = (p.x - r.min.x).abs() <= tol;
        let nr = (p.x - r.max.x).abs() <= tol;
        let nt = (p.y - r.min.y).abs() <= tol;
        let nb = (p.y - r.max.y).abs() <= tol;
        let ix = p.x >= r.min.x - tol && p.x <= r.max.x + tol;
        let iy = p.y >= r.min.y - tol && p.y <= r.max.y + tol;
        if nl && nt { return CropDragMode::ResizeNW; }
        if nr && nt { return CropDragMode::ResizeNE; }
        if nl && nb { return CropDragMode::ResizeSW; }
        if nr && nb { return CropDragMode::ResizeSE; }
        if nt && ix { return CropDragMode::ResizeN; }
        if nb && ix { return CropDragMode::ResizeS; }
        if nl && iy { return CropDragMode::ResizeW; }
        if nr && iy { return CropDragMode::ResizeE; }
        if r.contains(p) { return CropDragMode::MoveBox; }
        CropDragMode::MoveImage
    }

    fn apply_crop(&mut self) -> RgbImage {
        self.ensure_rotated();
        let eff_scale = (self.base_scale * self.zoom).max(0.001);
        let final_img = if self.fine_rot.abs() > 0.005 {
            rotate_image_white_bg(&self.rot_img, self.fine_rot)
        } else {
            self.rot_img.clone()
        };
        let rw = final_img.width() as f32;
        let rh = final_img.height() as f32;
        let img_cx = CROP_CANVAS_W * 0.5 + self.pan.x;
        let img_cy = CROP_CANVAS_H * 0.5 + self.pan.y;
        let x0 = rw * 0.5 + (self.crop_box.min.x - img_cx) / eff_scale;
        let y0 = rh * 0.5 + (self.crop_box.min.y - img_cy) / eff_scale;
        let x1 = rw * 0.5 + (self.crop_box.max.x - img_cx) / eff_scale;
        let y1 = rh * 0.5 + (self.crop_box.max.y - img_cy) / eff_scale;
        extract_crop_white_bg(&final_img, x0, y0, x1, y1, OUT_W, OUT_H)
    }
}

struct AddPresetModal {
    name: String,
    raw_src: Option<RgbImage>,
    cropped: Option<RgbImage>,
    tex: Option<TextureHandle>,
    tex_dirty: bool,
}

#[derive(Clone, Copy)]
struct ThemePalette {
    header_bg: Color32,
    sidebar_bg: Color32,
    bottom_bar_bg: Color32,
    card_bg: Color32,
    canvas_bg: Color32,
    border: Color32,
    panel_divider: Color32,
    text: Color32,
    muted: Color32,
    accent: Color32,
    accent_soft: Color32,
    accent_border: Color32,
    cta_bg: Color32,
    btn_bg: Color32,
    btn_fg: Color32,
    paper_shadow: Color32,
    rounding: f32,
}

impl ThemePalette {
    fn from_name(name: &str) -> Self {
        match name {
            "dark" => Self {
                header_bg: Color32::from_rgb(30, 34, 40),
                sidebar_bg: Color32::from_rgb(24, 27, 32),
                bottom_bar_bg: Color32::from_rgb(20, 23, 28),
                card_bg: Color32::from_rgb(34, 39, 46),
                canvas_bg: Color32::from_rgb(17, 19, 23),
                border: Color32::from_rgb(55, 62, 71),
                panel_divider: Color32::from_rgb(82, 92, 106),
                text: Color32::from_rgb(230, 237, 243),
                muted: Color32::from_rgb(139, 148, 158),
                accent: Color32::from_rgb(47, 129, 247),
                accent_soft: Color32::from_rgb(28, 45, 72),
                accent_border: Color32::from_rgb(56, 139, 253),
                cta_bg: Color32::from_rgb(35, 134, 54),
                btn_bg: Color32::from_rgb(41, 46, 54),
                btn_fg: Color32::from_rgb(230, 237, 243),
                paper_shadow: Color32::from_rgb(8, 10, 13),
                rounding: 6.0,
            },
            "classic" => Self {
                header_bg: Color32::from_rgb(255, 219, 187),      // #FFDBBB
                sidebar_bg: Color32::from_rgb(235, 226, 217),     // soft #CCBEB1
                bottom_bar_bg: Color32::from_rgb(222, 209, 197),  // warm stone
                card_bg: Color32::from_rgb(255, 248, 241),        // warm ivory
                canvas_bg: Color32::from_rgb(204, 190, 177),      // #CCBEB1
                border: Color32::from_rgb(184, 162, 142),         // soft taupe
                panel_divider: Color32::from_rgb(153, 126, 103),  // #997E67
                text: Color32::from_rgb(66, 46, 29),              // deep espresso
                muted: Color32::from_rgb(122, 97, 76),            // muted cocoa
                accent: Color32::from_rgb(102, 73, 48),           // #664930
                accent_soft: Color32::from_rgb(255, 219, 187),    // #FFDBBB
                accent_border: Color32::from_rgb(153, 126, 103),  // #997E67
                cta_bg: Color32::from_rgb(102, 73, 48),           // #664930
                btn_bg: Color32::from_rgb(255, 244, 232),         // warm cream
                btn_fg: Color32::from_rgb(77, 54, 34),            // espresso text
                paper_shadow: Color32::from_rgb(142, 118, 96),    // warm shadow
                rounding: 5.0,
            },
            _ => Self {
                header_bg: Color32::from_rgb(247, 248, 250),
                sidebar_bg: Color32::from_rgb(243, 244, 246),
                bottom_bar_bg: Color32::from_rgb(234, 236, 239),
                card_bg: Color32::WHITE,
                canvas_bg: Color32::from_rgb(221, 224, 229),
                border: Color32::from_rgb(207, 212, 220),
                panel_divider: Color32::from_rgb(152, 162, 176),
                text: Color32::from_rgb(17, 24, 39),
                muted: Color32::from_rgb(87, 96, 106),
                accent: Color32::from_rgb(0, 51, 153),
                accent_soft: Color32::from_rgb(232, 238, 249),
                accent_border: Color32::from_rgb(197, 214, 243),
                cta_bg: Color32::from_rgb(31, 41, 55),
                btn_bg: Color32::WHITE,
                btn_fg: Color32::from_rgb(36, 41, 47),
                paper_shadow: Color32::from_rgb(185, 192, 202),
                rounding: 6.0,
            },
        }
    }
}
enum BgEvent {
    ScannersFound { scanners: Vec<ScannerInfo>, silent: bool },
    ScanDone { target: CropTarget, result: Result<(RgbImage, u32, String, ScanMeta), String> },
    PrintDone(Result<String, String>),
    ManualDuplexStep1Done { result: Result<(), String>, job: ManualDuplexJob },
}

struct ManualDuplexJob {
    printer_name: String,
    paper_size: String,
    interval_mm: f32,
    off_x_mm: f32,
    off_y_mm: f32,
    p2: Vec<Option<RgbImage>>,
    custom_devmode: Option<Vec<u8>>,
    draw_crop_marks_p2: bool,
}

pub struct KtpApp {
    cfg: AppConfig,
    printers: Vec<String>,
    printer_can_duplex: bool,
    scanners: Vec<ScannerInfo>,
    custom_devmode: Option<Vec<u8>>,
    manual_duplex_modal: Option<ManualDuplexJob>,

    front_a: FrontCardState,
    front_b: FrontCardState,
    active_slot: FrontSlot,
    active_back_tab: FrontSlot,
    preview_tab: PreviewTab,

    preset_raw: HashMap<String, RgbImage>,
    preset_filtered: HashMap<String, RgbImage>,
    preset_tex: HashMap<String, TextureHandle>,

    settings_open: bool,
    guide_open: bool,
    sec_scanner_open: bool,
    sec_filter_open: bool,
    sec_printer_open: bool,

    crop_modal: Option<CropModal>,
    add_preset_modal: Option<AddPresetModal>,
    confirm_delete_preset: Option<String>,

    is_scanning: bool,
    is_printing: bool,
    is_checking_scanner: bool,
    last_scanner_poll: Instant,
    status_msg: String,
    status_error: bool,

    tx: Sender<BgEvent>,
    rx: Receiver<BgEvent>,
    textures_need_sync: bool,
    init_frame_count: u8,
    bg_pattern_tex: Option<TextureHandle>,
    bg_pattern_theme: String,
    guide_scan_tex: Option<TextureHandle>,
    guide_scan_tex_en: Option<TextureHandle>,
    front_a_rect: Option<Rect>,
    front_b_rect: Option<Rect>,
}

impl KtpApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let mut cfg = AppConfig::load();
        let printers = list_windows_printers();
        let has_physical = printers.iter().any(|p| !is_virtual_printer(p));
        if cfg.printer_name.is_empty()
            || !printers.contains(&cfg.printer_name)
            || (has_physical && is_virtual_printer(&cfg.printer_name))
        {
            let win_def = get_default_windows_printer().filter(|p| printers.contains(p) && !is_virtual_printer(p));
            let first_phys = printers.iter().find(|p| !is_virtual_printer(p)).cloned();
            cfg.printer_name = win_def
                .or(first_phys)
                .or_else(|| printers.first().cloned())
                .unwrap_or_default();
            cfg.save();
        }
        let printer_can_duplex = printer_supports_duplex(&cfg.printer_name);

        let guide_open = cfg.show_guide_on_startup;
        let (tx, rx) = mpsc::channel();
        let mut app = Self {
            cfg,
            printers,
            printer_can_duplex,
            scanners: Vec::new(),
            custom_devmode: None,
            manual_duplex_modal: None,
            front_a: FrontCardState::default(),
            front_b: FrontCardState::default(),
            active_slot: FrontSlot::A,
            active_back_tab: FrontSlot::A,
            preview_tab: PreviewTab::SideBySide,
            preset_raw: HashMap::new(),
            preset_filtered: HashMap::new(),
            preset_tex: HashMap::new(),
            settings_open: false,
            guide_open,
            sec_scanner_open: false,
            sec_filter_open: false,
            sec_printer_open: false,
            crop_modal: None,
            add_preset_modal: None,
            confirm_delete_preset: None,
            is_scanning: false,
            is_printing: false,
            is_checking_scanner: false,
            last_scanner_poll: Instant::now(),
            status_msg: "Siap. Taruh KTP di pojok kaca (jarak 0,5 mm) lalu tekan F2 untuk Scan.".into(),
            status_error: false,
            tx,
            rx,
            textures_need_sync: true,
            init_frame_count: 0,
            bg_pattern_tex: None,
            bg_pattern_theme: String::new(),
            guide_scan_tex: None,
            guide_scan_tex_en: None,
            front_a_rect: None,
            front_b_rect: None,
        };

        Self::setup_fonts(&cc.egui_ctx);
        app.apply_theme(&cc.egui_ctx);
        app.load_presets_from_disk();
        app.refresh_devices(cc.egui_ctx.clone(), true);
        app
    }

    fn palette(&self) -> ThemePalette {
        ThemePalette::from_name(&self.cfg.ui_theme)
    }

    fn is_en(&self) -> bool {
        self.cfg.ui_lang.eq_ignore_ascii_case("en")
    }


    fn ensure_bg_pattern(&mut self, ctx: &egui::Context) {
        if self.bg_pattern_tex.is_some() && self.bg_pattern_theme == self.cfg.ui_theme {
            return;
        }
        let (base, stripe) = match self.cfg.ui_theme.as_str() {
            "dark" => (Color32::from_rgb(18, 21, 26), Color32::from_rgb(26, 30, 38)),
            "classic" => (Color32::from_rgb(204, 190, 177), Color32::from_rgb(189, 173, 158)),
            _ => (Color32::from_rgb(212, 216, 222), Color32::from_rgb(198, 203, 211)),
        };
        let tile = 6usize;
        let mut pixels = Vec::with_capacity(tile * tile);
        for y in 0..tile {
            for x in 0..tile {
                let d = (x + y) % tile;
                pixels.push(if d == 0 || d == 1 { stripe } else { base });
            }
        }
        let img = egui::ColorImage {
            size: [tile, tile],
            pixels,
        };
        let opts = TextureOptions {
            magnification: egui::TextureFilter::Nearest,
            minification: egui::TextureFilter::Nearest,
            wrap_mode: egui::TextureWrapMode::Repeat,
            mipmap_mode: None,
        };
        self.bg_pattern_tex = Some(ctx.load_texture("bg_diag_pattern", img, opts));
        self.bg_pattern_theme = self.cfg.ui_theme.clone();
    }

    fn paint_bg_pattern(&self, painter: &egui::Painter, rect: Rect) {
        if let Some(tex) = &self.bg_pattern_tex {
            let tile = 6.0_f32;
            let uv = Rect::from_min_max(
                Pos2::ZERO,
                Pos2::new(rect.width() / tile, rect.height() / tile),
            );
            painter.image(tex.id(), rect, uv, Color32::WHITE);
        }
    }

    fn setup_fonts(ctx: &egui::Context) {
        let mut fonts = egui::FontDefinitions::default();
        for path in [
            r"C:\Windows\Fonts\segoeui.ttf",
            r"C:\Windows\Fonts\calibri.ttf",
            r"C:\Windows\Fonts\arial.ttf",
        ] {
            if let Ok(bytes) = std::fs::read(path) {
                fonts.font_data.insert(
                    "win_ui".to_owned(),
                    egui::FontData::from_owned(bytes),
                );
                if let Some(fam) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
                    fam.insert(0, "win_ui".to_owned());
                }
                break;
            }
        }
        ctx.set_fonts(fonts);
    }

    fn apply_theme(&self, ctx: &egui::Context) {
        let pal = self.palette();
        let mut visuals = if self.cfg.ui_theme == "dark" {
            egui::Visuals::dark()
        } else {
            egui::Visuals::light()
        };
        visuals.panel_fill = pal.sidebar_bg;
        visuals.window_fill = pal.card_bg;
        visuals.window_rounding = Rounding::same(pal.rounding + 2.0);
        visuals.window_stroke = Stroke::new(1.0_f32, pal.border);
        visuals.widgets.noninteractive.bg_fill = pal.card_bg;
        visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, pal.text);
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.2_f32, pal.panel_divider);
        visuals.widgets.noninteractive.rounding = Rounding::same(pal.rounding);
        let slider_rail_bg = if self.cfg.ui_theme == "dark" {
            Color32::from_rgb(71, 85, 105)
        } else if self.cfg.ui_theme == "classic" {
            Color32::from_rgb(204, 190, 177)
        } else {
            Color32::from_rgb(203, 213, 225)
        };
        let hover_bg = if self.cfg.ui_theme == "dark" {
            Color32::from_rgb(52, 58, 68)
        } else if self.cfg.ui_theme == "classic" {
            Color32::from_rgb(255, 229, 206)
        } else {
            Color32::from_rgb(238, 242, 248)
        };

        visuals.slider_trailing_fill = true;
        visuals.widgets.inactive.weak_bg_fill = pal.btn_bg;
        visuals.widgets.inactive.bg_fill = slider_rail_bg;
        visuals.widgets.inactive.fg_stroke = Stroke::new(1.5_f32, pal.btn_fg);
        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, pal.border);
        visuals.widgets.inactive.rounding = Rounding::same(pal.rounding);
        visuals.widgets.hovered.weak_bg_fill = hover_bg;
        visuals.widgets.hovered.bg_fill = pal.accent_soft;
        visuals.widgets.hovered.fg_stroke = Stroke::new(1.8_f32, pal.accent);
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.2_f32, pal.accent);
        visuals.widgets.hovered.rounding = Rounding::same(pal.rounding);
        visuals.widgets.active.weak_bg_fill = pal.accent_soft;
        visuals.widgets.active.bg_fill = pal.accent_soft;
        visuals.widgets.active.fg_stroke = Stroke::new(1.5_f32, pal.text);
        visuals.widgets.active.bg_stroke = Stroke::new(1.2_f32, pal.accent);
        visuals.widgets.active.rounding = Rounding::same(pal.rounding);
        visuals.selection.bg_fill = pal.accent;
        visuals.selection.stroke = Stroke::new(1.0_f32, Color32::WHITE);

        let mut style = (*ctx.style()).clone();
        style.visuals = visuals;
        style.animation_time = 0.12;
        style.spacing.button_padding = Vec2::new(11.0, 5.5);
        style.spacing.item_spacing = Vec2::new(8.0, 7.0);
        style.spacing.interact_size = Vec2::new(40.0, 26.0);
        style.spacing.slider_width = 132.0;
        style.spacing.slider_rail_height = 8.0;
        style.spacing.window_margin = egui::Margin::same(14.0);
        style.text_styles.insert(egui::TextStyle::Body, egui::FontId::proportional(13.0));
        style.text_styles.insert(egui::TextStyle::Button, egui::FontId::proportional(12.5));
        style.text_styles.insert(egui::TextStyle::Small, egui::FontId::proportional(11.5));
        style.text_styles.insert(egui::TextStyle::Heading, egui::FontId::proportional(16.0));
        ctx.set_style(style);
    }
    fn set_status(&mut self, msg: impl Into<String>, error: bool) {
        self.status_msg = msg.into();
        self.status_error = error;
    }

    fn load_presets_from_disk(&mut self) {
        self.preset_raw.clear();
        self.preset_filtered.clear();
        self.preset_tex.clear();
        let dir = presets_dir();
        let mut valid = Vec::new();
        for p in self.cfg.presets.clone() {
            let path = dir.join(&p.filename);
            if let Ok(img) = image::open(&path) {
                let rgb = img.to_rgb8();
                let filt = apply_card_filter(&rgb, &self.cfg, true);
                self.preset_raw.insert(p.id.clone(), rgb);
                self.preset_filtered.insert(p.id.clone(), filt);
                valid.push(p);
            }
        }
        if valid.len() != self.cfg.presets.len() {
            self.cfg.presets = valid;
            self.cfg.save();
        }
        if self.cfg.selected_back_a.is_none() {
            self.cfg.selected_back_a = self.cfg.default_back_id.clone();
        }
        if self.cfg.selected_back_b.is_none() {
            self.cfg.selected_back_b = self.cfg.default_back_id.clone();
        }
        self.textures_need_sync = true;
    }

    fn reprocess_all_cards(&mut self) {
        if let Some(c) = &self.front_a.cropped {
            self.front_a.filtered = Some(apply_card_filter(c, &self.cfg, false));
        }
        if let Some(c) = &self.front_b.cropped {
            self.front_b.filtered = Some(apply_card_filter(c, &self.cfg, false));
        }
        for (id, raw) in &self.preset_raw {
            self.preset_filtered
                .insert(id.clone(), apply_card_filter(raw, &self.cfg, true));
        }
        self.textures_need_sync = true;
    }

    fn sync_textures(&mut self, ctx: &egui::Context) {
        if !self.textures_need_sync {
            return;
        }
        self.textures_need_sync = false;

        if let Some(img) = &self.front_a.filtered {
            let ci = rgb_to_egui_color_image(img);
            self.front_a.tex = Some(ctx.load_texture("front_a_tex", ci, TextureOptions::LINEAR));
        } else {
            self.front_a.tex = None;
        }

        if let Some(img) = &self.front_b.filtered {
            let ci = rgb_to_egui_color_image(img);
            self.front_b.tex = Some(ctx.load_texture("front_b_tex", ci, TextureOptions::LINEAR));
        } else {
            self.front_b.tex = None;
        }

        self.preset_tex.clear();
        for (id, img) in &self.preset_filtered {
            let ci = rgb_to_egui_color_image(img);
            let h = ctx.load_texture(format!("preset_tex_{id}"), ci, TextureOptions::LINEAR);
            self.preset_tex.insert(id.clone(), h);
        }
    }

    fn active_scanner(&self) -> Option<&ScannerInfo> {
        if !self.cfg.scanner_device_id.is_empty() {
            if let Some(s) = self.scanners.iter().find(|s| s.id == self.cfg.scanner_device_id) {
                return Some(s);
            }
        }
        self.scanners.first()
    }

    fn refresh_devices(&mut self, ctx: egui::Context, silent: bool) {
        if self.is_checking_scanner && silent {
            return;
        }
        if !silent {
            self.printers = list_windows_printers();
            self.printer_can_duplex = printer_supports_duplex(&self.cfg.printer_name);
        }
        self.is_checking_scanner = true;
        self.last_scanner_poll = Instant::now();
        let saved_ip = self.cfg.scanner_network_ip.clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let scanners = list_all_scanners(&saved_ip);
            let _ = tx.send(BgEvent::ScannersFound { scanners, silent });
            ctx.request_repaint();
        });
    }

    fn trigger_scan(&mut self, ctx: egui::Context, target: Option<CropTarget>) {
        if self.is_scanning {
            return;
        }
        let resolved_target = target.unwrap_or_else(|| {
            if self.cfg.package_mode == "double" {
                CropTarget::DualFront
            } else {
                CropTarget::Front(FrontSlot::A)
            }
        });

        let gap_x = self.cfg.scan_gap_x;
        let gap_y = self.cfg.scan_gap_y;
        let orient = self.cfg.scan_orientation.clone();
        let is_a4 = orient == "a4";
        let is_portrait = orient == "portrait";
        let is_dual = resolved_target == CropTarget::DualFront;

        let (scan_w_mm, scan_h_mm) = if is_a4 {
            (210.0f32, 297.0f32)
        } else if is_dual {
            if is_portrait {
                ((CARD_H_MM * 2.0 + gap_x + 35.0).min(210.0), (CARD_W_MM + gap_y + 18.0).min(297.0))
            } else {
                ((CARD_W_MM * 2.0 + gap_x + 35.0).min(210.0), (CARD_H_MM + gap_y + 20.0).min(297.0))
            }
        } else if is_portrait {
            ((CARD_H_MM + gap_x + 15.0).min(210.0), (CARD_W_MM + gap_y + 15.0).min(297.0))
        } else {
            ((CARD_W_MM + gap_x + 15.0).min(210.0), (CARD_H_MM + gap_y + 15.0).min(297.0))
        };

        let req_dpi: u32 = if is_a4 { 300 } else { 600 };
        let color_mode = self.cfg.scan_color_mode.clone();
        let dev_id = self.cfg.scanner_device_id.clone();
        let saved_ip = self.cfg.scanner_network_ip.clone();
        let known_scanners = self.scanners.clone();

        self.is_scanning = true;
        let scan_desc = if is_dual { "Memindai 2 kartu sekaligus" } else { "Memindai via Network" };
        self.set_status(
            format!("{scan_desc} ({scan_w_mm:.0}×{scan_h_mm:.0} mm, {req_dpi} DPI)..."),
            false,
        );

        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let pick = if !dev_id.is_empty() {
                known_scanners.iter().find(|s| s.id == dev_id).cloned()
            } else {
                known_scanners.first().cloned()
            };

            let scanner_opt = pick.or_else(|| {
                let fresh = list_all_scanners(&saved_ip);
                fresh.first().cloned()
            });

            let result = match scanner_opt {
                Some(sc) => scan_flatbed(&sc, req_dpi, scan_w_mm, scan_h_mm, &color_mode).map(
                    |(img, actual_dpi, name)| {
                        let meta = ScanMeta {
                            dpi: actual_dpi as f32,
                            gap_x,
                            gap_y,
                            is_vertical: is_portrait,
                        };
                        (img, actual_dpi, name, meta)
                    },
                ),
                None => Err(
                    "Scanner belum terdeteksi. Pastikan scanner USB/Wi-Fi menyala dan driver atau IP Network sudah aktif."
                        .into(),
                ),
            };

            let _ = tx.send(BgEvent::ScanDone {
                target: resolved_target,
                result,
            });
            ctx.request_repaint();
        });
    }

    fn slot_mut(&mut self, slot: FrontSlot) -> &mut FrontCardState {
        match slot {
            FrontSlot::A => &mut self.front_a,
            FrontSlot::B => &mut self.front_b,
        }
    }

    fn load_front_image(&mut self, slot: FrontSlot, raw: RgbImage, open_crop: bool) {
        let cropped = auto_center_crop(&raw);
        let filtered = apply_card_filter(&cropped, &self.cfg, false);
        let st = self.slot_mut(slot);
        st.raw = Some(raw.clone());
        st.cropped = Some(cropped);
        st.filtered = Some(filtered);
        st.scan_meta = None;
        self.textures_need_sync = true;

        if open_crop {
            let lbl = if slot == FrontSlot::A { "Kartu A" } else { "Kartu B" };
            self.crop_modal = Some(CropModal::new(
                CropTarget::Front(slot),
                format!("Edit & Luruskan {lbl} (8,6 × 5,6 cm)"),
                raw,
                None,
            ));
        }
    }

    fn upload_front_file(&mut self, slot: FrontSlot) {
        if let Some(path) = rfd::FileDialog::new()
            .set_title("Pilih Gambar Kartu Depan")
            .add_filter("Gambar", &["jpg", "jpeg", "png", "bmp", "webp"])
            .pick_file()
        {
            match image::open(&path) {
                Ok(img) => {
                    self.load_front_image(slot, img.to_rgb8(), true);
                    self.set_status(
                        format!(
                            "Gambar dimuat: {}",
                            path.file_name().and_then(|s| s.to_str()).unwrap_or("")
                        ),
                        false,
                    );
                }
                Err(e) => self.set_status(format!("Gagal membuka gambar: {e}"), true),
            }
        }
    }

    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        if dropped.is_empty() {
            return;
        }
        let mut images_to_load: Vec<(String, RgbImage)> = Vec::new();
        for f in &dropped {
            if let Some(path) = &f.path {
                if let Ok(img) = image::open(path) {
                    let fname = path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("gambar")
                        .to_string();
                    images_to_load.push((fname, img.to_rgb8()));
                }
            } else if let Some(bytes) = &f.bytes {
                if let Ok(img) = image::load_from_memory(bytes) {
                    let fname = if f.name.is_empty() { "gambar".to_string() } else { f.name.clone() };
                    images_to_load.push((fname, img.to_rgb8()));
                }
            }
        }
        if images_to_load.is_empty() {
            self.set_status("File yang dijatuhkan bukan gambar yang didukung (JPG/PNG/BMP/WEBP).", true);
            return;
        }

        let ptr = ctx.input(|i| i.pointer.hover_pos().or(i.pointer.latest_pos()));
        if self.cfg.package_mode == "double" {
            if images_to_load.len() >= 2 {
                let (name_a, img_a) = images_to_load.remove(0);
                let (name_b, img_b) = images_to_load.remove(0);
                self.load_front_image(FrontSlot::A, img_a, false);
                self.load_front_image(FrontSlot::B, img_b, false);
                self.active_slot = FrontSlot::A;
                self.set_status(
                    format!("2 gambar dimuat via Drag & Drop: Kartu A ({name_a}) & Kartu B ({name_b})."),
                    false,
                );
            } else {
                let (fname, img) = images_to_load.remove(0);
                let target_slot = match (ptr, self.front_a_rect, self.front_b_rect) {
                    (Some(p), _, Some(rb)) if rb.contains(p) => FrontSlot::B,
                    (Some(p), Some(ra), _) if ra.contains(p) => FrontSlot::A,
                    _ => self.active_slot,
                };
                self.active_slot = target_slot;
                self.load_front_image(target_slot, img, true);
                let lbl = if target_slot == FrontSlot::A { "Kartu A" } else { "Kartu B" };
                self.set_status(format!("Gambar dimuat ke {lbl} (Drag & Drop): {fname}"), false);
            }
        } else {
            let (fname, img) = images_to_load.remove(0);
            self.active_slot = FrontSlot::A;
            self.load_front_image(FrontSlot::A, img, true);
            self.set_status(format!("Gambar dimuat ke Kartu Depan (Drag & Drop): {fname}"), false);
        }
    }

    fn save_new_preset(&mut self, name: String, cropped: RgbImage) {
        let _ = std::fs::create_dir_all(presets_dir());
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let id = format!("preset_{ts}");
        let filename = format!("{id}.png");
        let path = presets_dir().join(&filename);
        if let Err(e) = cropped.save(&path) {
            self.set_status(format!("Gagal menyimpan preset: {e}"), true);
            return;
        }
        let filtered = apply_card_filter(&cropped, &self.cfg, true);
        self.preset_raw.insert(id.clone(), cropped);
        self.preset_filtered.insert(id.clone(), filtered);
        self.cfg.presets.push(PresetEntry {
            id: id.clone(),
            name: name.clone(),
            filename,
        });
        if self.cfg.default_back_id.is_none() {
            self.cfg.default_back_id = Some(id.clone());
        }
        if self.cfg.package_mode == "single" {
            self.cfg.selected_back_a = Some(id.clone());
        } else if self.active_back_tab == FrontSlot::A {
            self.cfg.selected_back_a = Some(id.clone());
        } else {
            self.cfg.selected_back_b = Some(id.clone());
        }
        self.cfg.save();
        self.textures_need_sync = true;
        self.set_status(format!("Preset sisi belakang '{name}' tersimpan permanen."), false);
    }

    fn delete_preset(&mut self, id: &str) {
        if let Some(pos) = self.cfg.presets.iter().position(|p| p.id == id) {
            let entry = self.cfg.presets.remove(pos);
            let _ = std::fs::remove_file(presets_dir().join(&entry.filename));
            self.preset_raw.remove(id);
            self.preset_filtered.remove(id);
            self.preset_tex.remove(id);
            if self.cfg.default_back_id.as_deref() == Some(id) {
                self.cfg.default_back_id = self.cfg.presets.first().map(|p| p.id.clone());
            }
            if self.cfg.selected_back_a.as_deref() == Some(id) {
                self.cfg.selected_back_a = self.cfg.default_back_id.clone();
            }
            if self.cfg.selected_back_b.as_deref() == Some(id) {
                self.cfg.selected_back_b = self.cfg.default_back_id.clone();
            }
            self.cfg.save();
            self.textures_need_sync = true;
            self.set_status(format!("Preset '{}' dihapus.", entry.name), false);
        }
    }

    fn build_pages_textures(&self) -> (Vec<Option<&TextureHandle>>, Vec<Option<&TextureHandle>>) {
        let spec = paper_spec(&self.cfg.paper_size);
        let fa = self.front_a.tex.as_ref();
        let fb = self.front_b.tex.as_ref();
        let ba = self.cfg.selected_back_a.as_ref().and_then(|id| self.preset_tex.get(id));
        let bb = self.cfg.selected_back_b.as_ref().and_then(|id| self.preset_tex.get(id));

        let mut p1 = Vec::with_capacity(spec.cols * spec.rows);
        let mut p2 = Vec::with_capacity(spec.cols * spec.rows);
        if self.cfg.package_mode == "single" {
            for _ in 0..(spec.cols * spec.rows) {
                p1.push(fa);
                p2.push(ba);
            }
        } else {
            for _ in 0..spec.rows {
                p1.push(fa);
                p1.push(fb);
                p2.push(bb);
                p2.push(ba);
            }
        }
        (p1, p2)
    }

    fn build_pages_images(&self) -> (Vec<Option<RgbImage>>, Vec<Option<RgbImage>>) {
        let spec = paper_spec(&self.cfg.paper_size);
        let fa = self.front_a.filtered.clone();
        let fb = self.front_b.filtered.clone();
        let ba = self.cfg.selected_back_a.as_ref().and_then(|id| self.preset_filtered.get(id)).cloned();
        let bb = self.cfg.selected_back_b.as_ref().and_then(|id| self.preset_filtered.get(id)).cloned();

        let mut p1 = Vec::with_capacity(spec.cols * spec.rows);
        let mut p2 = Vec::with_capacity(spec.cols * spec.rows);
        if self.cfg.package_mode == "single" {
            for _ in 0..(spec.cols * spec.rows) {
                p1.push(fa.clone());
                p2.push(ba.clone());
            }
        } else {
            for _ in 0..spec.rows {
                p1.push(fa.clone());
                p1.push(fb.clone());
                p2.push(bb.clone());
                p2.push(ba.clone());
            }
        }
        (p1, p2)
    }

    fn trigger_print(&mut self, ctx: egui::Context) {
        if self.is_printing {
            return;
        }
        if self.cfg.printer_name.is_empty() {
            self.set_status("Belum ada printer yang dipilih.", true);
            return;
        }
        let (p1, p2) = self.build_pages_images();
        let mode = self.cfg.print_mode.clone();

        if mode != "back_only" && p1.iter().all(|c| c.is_none()) {
            self.set_status("Kartu Depan masih kosong! Scan (F2) atau pilih file terlebih dahulu.", true);
            return;
        }
        if mode == "back_only" && p2.iter().all(|c| c.is_none()) {
            self.set_status("Sisi Belakang belum dipilih! Pilih atau tambah Preset Belakang.", true);
            return;
        }

        let printer_name = self.cfg.printer_name.clone();
        let paper_size = self.cfg.paper_size.clone();
        let interval = self.cfg.interval_mm;
        let off_x = self.cfg.offset_x_mm;
        let off_y = self.cfg.offset_y_mm;
        let custom_dm = self.custom_devmode.clone();
        let cm_p1 = self.cfg.show_crop_marks;
        let cm_p2 = self.cfg.show_crop_marks && !self.cfg.crop_marks_front_only;
        let use_manual_duplex = mode == "duplex" && !self.printer_can_duplex;

        self.is_printing = true;
        if use_manual_duplex {
            self.set_status(format!("Manual Duplex: mencetak Halaman 1 (Depan) ke {printer_name}..."), false);
        } else {
            self.set_status(format!("Mengirim ke printer {printer_name}..."), false);
        }

        let tx = self.tx.clone();
        std::thread::spawn(move || {
            if use_manual_duplex {
                let p1_refs: Vec<Option<&RgbImage>> = p1.iter().map(|o| o.as_ref()).collect();
                let specs = vec![PagePrintSpec { cards: p1_refs, off_x_mm: 0.0, off_y_mm: 0.0, draw_crop_marks: cm_p1 }];
                let res = print_pages_gdi(&printer_name, &specs, interval, &paper_size, false, custom_dm.as_deref());
                let job = ManualDuplexJob {
                    printer_name,
                    paper_size,
                    interval_mm: interval,
                    off_x_mm: off_x,
                    off_y_mm: off_y,
                    p2,
                    custom_devmode: custom_dm,
                    draw_crop_marks_p2: cm_p2,
                };
                let _ = tx.send(BgEvent::ManualDuplexStep1Done { result: res, job });
                ctx.request_repaint();
                return;
            }

            let p1_refs: Vec<Option<&RgbImage>> = p1.iter().map(|o| o.as_ref()).collect();
            let p2_refs: Vec<Option<&RgbImage>> = p2.iter().map(|o| o.as_ref()).collect();

            let (specs, duplex) = match mode.as_str() {
                "front_only" => (
                    vec![PagePrintSpec { cards: p1_refs, off_x_mm: 0.0, off_y_mm: 0.0, draw_crop_marks: cm_p1 }],
                    false,
                ),
                "back_only" => (
                    vec![PagePrintSpec { cards: p2_refs, off_x_mm: off_x, off_y_mm: off_y, draw_crop_marks: cm_p2 }],
                    false,
                ),
                _ => (
                    vec![
                        PagePrintSpec { cards: p1_refs, off_x_mm: 0.0, off_y_mm: 0.0, draw_crop_marks: cm_p1 },
                        PagePrintSpec { cards: p2_refs, off_x_mm: off_x, off_y_mm: off_y, draw_crop_marks: cm_p2 },
                    ],
                    true,
                ),
            };

            let res = print_pages_gdi(&printer_name, &specs, interval, &paper_size, duplex, custom_dm.as_deref())
                .map(|_| format!("Berhasil dikirim ke {printer_name} ({}).", if duplex { "Auto-Duplex 2 Hal" } else { "1 Hal" }));

            let _ = tx.send(BgEvent::PrintDone(res));
            ctx.request_repaint();
        });
    }

    fn trigger_manual_duplex_page2(&mut self, ctx: egui::Context, job: ManualDuplexJob) {
        if self.is_printing {
            return;
        }
        self.is_printing = true;
        self.set_status(format!("Manual Duplex: mencetak Halaman 2 (Belakang) ke {}...", job.printer_name), false);
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let p2_refs: Vec<Option<&RgbImage>> = job.p2.iter().map(|o| o.as_ref()).collect();
            let specs = vec![PagePrintSpec { cards: p2_refs, off_x_mm: job.off_x_mm, off_y_mm: job.off_y_mm, draw_crop_marks: job.draw_crop_marks_p2 }];
            let res = print_pages_gdi(
                &job.printer_name,
                &specs,
                job.interval_mm,
                &job.paper_size,
                false,
                job.custom_devmode.as_deref(),
            )
            .map(|_| format!("Manual Duplex selesai — Halaman 2 dikirim ke {}.", job.printer_name));
            let _ = tx.send(BgEvent::PrintDone(res));
            ctx.request_repaint();
        });
    }

    #[allow(dead_code)]
    fn export_pdf(&mut self) {
        let (p1, p2) = self.build_pages_images();
        if p1.iter().all(|c| c.is_none()) && p2.iter().all(|c| c.is_none()) {
            self.set_status("Belum ada kartu untuk diekspor ke PDF.", true);
            return;
        }
        let spec = paper_spec(&self.cfg.paper_size);
        if let Some(path) = rfd::FileDialog::new()
            .set_title(format!("Simpan PDF Siap Cetak ({})", spec.label))
            .set_file_name(format!("Cetak_ID_Card_{}.pdf", self.cfg.paper_size.to_ascii_uppercase()))
            .add_filter("PDF", &["pdf"])
            .save_file()
        {
            let p1_refs: Vec<Option<&RgbImage>> = p1.iter().map(|o| o.as_ref()).collect();
            let p2_refs: Vec<Option<&RgbImage>> = p2.iter().map(|o| o.as_ref()).collect();
            let cm_p1 = self.cfg.show_crop_marks;
            let cm_p2 = self.cfg.show_crop_marks && !self.cfg.crop_marks_front_only;
            let sheet1 = render_page_300dpi(&p1_refs, self.cfg.interval_mm, 0.0, 0.0, &self.cfg.paper_size, cm_p1);
            let sheet2 = render_page_300dpi(&p2_refs, self.cfg.interval_mm, self.cfg.offset_x_mm, self.cfg.offset_y_mm, &self.cfg.paper_size, cm_p2);
            match export_pages_pdf(&[sheet1, sheet2], &path, &self.cfg.paper_size) {
                Ok(()) => {
                    self.set_status(
                        format!("PDF tersimpan: {}", path.file_name().and_then(|s| s.to_str()).unwrap_or("")),
                        false,
                    );
                    let _ = std::process::Command::new("cmd")
                        .args(["/C", "start", "", path.to_string_lossy().as_ref()])
                        .spawn();
                }
                Err(e) => self.set_status(format!("Gagal ekspor PDF: {e}"), true),
            }
        }
    }

    fn poll_bg_events(&mut self) {
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                BgEvent::ScannersFound { scanners, silent } => {
                    self.is_checking_scanner = false;
                    self.last_scanner_poll = Instant::now();
                    self.scanners = scanners;
                    if let Some(first_net) = self.scanners.first() {
                        if self.cfg.scanner_network_ip.trim().is_empty() {
                            self.cfg.scanner_network_ip = first_net.host.clone();
                            self.cfg.save();
                        }
                        if !silent {
                            self.set_status(format!("Scanner network terhubung: {}", first_net.name), false);
                        }
                    } else if !silent {
                        self.set_status(
                            "Scanner belum terdeteksi. Periksa kabel USB atau koneksi Wi-Fi/LAN scanner.",
                            true,
                        );
                    }
                }
                BgEvent::ScanDone { target, result } => {
                    self.is_scanning = false;
                    match result {
                        Ok((img, actual_dpi, scanner_name, meta)) => match target {
                            CropTarget::DualFront => {
                                let split = split_two_cards_horizontal(&img, meta.dpi, meta.gap_x, meta.gap_y, meta.is_vertical);
                                let filt_a = apply_card_filter(&split.cropped_a, &self.cfg, false);
                                let filt_b = apply_card_filter(&split.cropped_b, &self.cfg, false);
                                self.front_a = FrontCardState {
                                    raw: Some(split.raw_a),
                                    cropped: Some(split.cropped_a),
                                    filtered: Some(filt_a),
                                    scan_meta: Some(meta),
                                    tex: None,
                                };
                                self.front_b = FrontCardState {
                                    raw: Some(split.raw_b),
                                    cropped: Some(split.cropped_b),
                                    filtered: Some(filt_b),
                                    scan_meta: Some(ScanMeta { gap_x: 3.0, ..meta }),
                                    tex: None,
                                };
                                self.textures_need_sync = true;
                                self.set_status(
                                    format!(
                                        "Scan 2 kartu selesai ({scanner_name}, {actual_dpi} DPI): A ({:+.1}°) & B ({:+.1}°) — siap cetak (Ctrl+P)!",
                                        split.angle_a, split.angle_b
                                    ),
                                    false,
                                );
                            }
                            CropTarget::Front(slot) => {
                                let cropped = auto_corner_crop(&img, meta.dpi, meta.gap_x, meta.gap_y, meta.is_vertical);
                                let filtered = apply_card_filter(&cropped, &self.cfg, false);
                                let st = self.slot_mut(slot);
                                st.raw = Some(img.clone());
                                st.cropped = Some(cropped);
                                st.filtered = Some(filtered);
                                st.scan_meta = Some(meta);
                                self.textures_need_sync = true;

                                let lbl = if slot == FrontSlot::A { "Kartu A" } else { "Kartu B" };
                                if self.cfg.scan_auto_crop_modal {
                                    self.crop_modal = Some(CropModal::new(
                                        CropTarget::Front(slot),
                                        format!("Edit & Luruskan {lbl} ({actual_dpi} DPI)"),
                                        img,
                                        Some(meta),
                                    ));
                                    self.set_status(
                                        format!("Scan {lbl} masuk ({scanner_name}). Cek bingkai lalu tekan Enter."),
                                        false,
                                    );
                                } else {
                                    self.set_status(
                                        format!("Scan {lbl} selesai & otomatis dipotong — siap cetak (Ctrl+P)!"),
                                        false,
                                    );
                                }

                                if self.cfg.package_mode == "double"
                                    && slot == FrontSlot::A
                                    && self.front_b.raw.is_none()
                                {
                                    self.active_slot = FrontSlot::B;
                                }
                            }
                            CropTarget::NewPreset => {
                                self.crop_modal = Some(CropModal::new(
                                    CropTarget::NewPreset,
                                    format!("Potong Preset Sisi Belakang ({actual_dpi} DPI)"),
                                    img,
                                    Some(meta),
                                ));
                                self.set_status(
                                    format!("Scan belakang masuk ({scanner_name}). Atur bingkai lalu Terapkan."),
                                    false,
                                );
                            }
                        },
                        Err(e) => self.set_status(format!("Gagal Scan: {e}"), true),
                    }
                }
                BgEvent::PrintDone(res) => {
                    self.is_printing = false;
                    match res {
                        Ok(msg) => self.set_status(msg, false),
                        Err(e) => self.set_status(format!("Gagal Cetak: {e}"), true),
                    }
                }
                BgEvent::ManualDuplexStep1Done { result, job } => {
                    self.is_printing = false;
                    match result {
                        Ok(()) => {
                            self.set_status("Halaman 1 selesai dikirim. Balik kertas lalu lanjut cetak Halaman 2.", false);
                            self.manual_duplex_modal = Some(job);
                        }
                        Err(e) => self.set_status(format!("Gagal Cetak Hal. 1: {e}"), true),
                    }
                }
            }
        }
    }
    fn draw_epson_m15140_logo(ui: &mut egui::Ui) {
        let size = Vec2::new(44.0, 44.0);
        let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::hover());
        resp.on_hover_text("Universal Printer & Scanner");
        let p = ui.painter();
        p.rect_filled(rect, 4.0, Color32::WHITE);
        p.rect_stroke(rect, 4.0, Stroke::new(1.0_f32, Color32::from_rgb(207, 212, 220)));

        let s = (rect.width() - 8.0) / 64.0;
        let ox = rect.min.x + 4.0;
        let oy = rect.min.y + 4.0;
        let r = |x: f32, y: f32, w: f32, h: f32| {
            Rect::from_min_size(Pos2::new(ox + x * s, oy + y * s), Vec2::new(w * s, h * s))
        };
        let stroke_body = Stroke::new(1.2_f32, Color32::from_rgb(51, 65, 85));

        // Top ADF feeder tray
        p.rect_filled(r(14.0, 11.0, 34.0, 5.0), 1.0, Color32::from_rgb(229, 232, 236));
        p.rect_stroke(r(14.0, 11.0, 34.0, 5.0), 1.0, stroke_body);
        p.rect_filled(r(19.0, 8.0, 20.0, 3.0), 1.0, Color32::from_rgb(71, 85, 105));

        // Scanner flatbed lid
        p.rect_filled(r(9.0, 16.0, 46.0, 5.0), 1.0, Color32::from_rgb(248, 250, 252));
        p.rect_stroke(r(9.0, 16.0, 46.0, 5.0), 1.0, stroke_body);

        // Main upper body
        p.rect_filled(r(8.0, 21.0, 48.0, 15.0), 1.5, Color32::WHITE);
        p.rect_stroke(r(8.0, 21.0, 48.0, 15.0), 1.5, stroke_body);
        // Epson Blue accent stripe
        p.rect_filled(r(9.5, 21.6, 45.0, 1.5), 0.0, Color32::from_rgb(100, 116, 139));

        // Tilted dark control panel + LCD
        p.rect_filled(r(12.0, 24.5, 22.0, 7.0), 1.0, Color32::from_rgb(30, 41, 59));
        p.rect_filled(r(14.5, 26.2, 9.0, 3.4), 0.5, Color32::from_rgb(56, 189, 248));
        p.circle_filled(Pos2::new(ox + 31.5 * s, oy + 28.0 * s), 1.1 * s, Color32::from_rgb(34, 197, 94));

        // Right EcoTank black ink window
        p.rect_filled(r(47.0, 24.5, 6.0, 9.5), 1.0, Color32::from_rgb(226, 232, 240));
        p.rect_stroke(r(47.0, 24.5, 6.0, 9.5), 1.0, Stroke::new(1.0_f32, Color32::from_rgb(51, 65, 85)));
        p.rect_filled(r(48.3, 28.0, 3.4, 5.0), 0.5, Color32::from_rgb(15, 23, 42));

        // Output paper tray slot
        p.rect_filled(r(12.0, 32.8, 31.0, 3.0), 0.5, Color32::from_rgb(203, 213, 225));

        // Dual lower paper cassettes
        p.rect_filled(r(9.0, 36.0, 46.0, 10.0), 1.0, Color32::from_rgb(241, 245, 249));
        p.rect_stroke(r(9.0, 36.0, 46.0, 10.0), 1.0, stroke_body);
        p.rect_filled(r(26.0, 39.5, 12.0, 2.8), 0.8, Color32::from_rgb(100, 116, 139));

        p.rect_filled(r(9.0, 46.0, 46.0, 10.0), 1.0, Color32::from_rgb(226, 232, 240));
        p.rect_stroke(r(9.0, 46.0, 46.0, 10.0), 1.0, stroke_body);
        p.rect_filled(r(26.0, 49.5, 12.0, 2.8), 0.8, Color32::from_rgb(100, 116, 139));

        // Rubber feet
        p.rect_filled(r(12.0, 56.0, 6.0, 2.0), 0.5, Color32::from_rgb(30, 41, 59));
        p.rect_filled(r(46.0, 56.0, 6.0, 2.0), 0.5, Color32::from_rgb(30, 41, 59));
    }

    fn draw_header(&mut self, ctx: &egui::Context) {
        let pal = self.palette();
        egui::TopBottomPanel::top("header_bar")
            .frame(
                egui::Frame::none()
                    .fill(pal.header_bg)
                    .stroke(Stroke::new(1.5_f32, pal.panel_divider))
                    .inner_margin(egui::Margin::symmetric(12.0, 8.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    Self::draw_epson_m15140_logo(ui);
                    ui.add_space(6.0);

                    let en = self.is_en();
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Tools Copy ID Card").color(pal.text).size(14.5).strong());
                            egui::Frame::none()
                                .fill(pal.accent)
                                .rounding(Rounding::same(4.0))
                                .inner_margin(egui::Margin::symmetric(5.0, 1.0))
                                .show(ui, |ui| {
                                    ui.label(RichText::new(APP_VERSION).color(Color32::WHITE).size(10.0).strong());
                                });
                            egui::Frame::none()
                                .fill(pal.accent_soft)
                                .stroke(Stroke::new(1.0_f32, pal.accent_border))
                                .rounding(Rounding::same(pal.rounding))
                                .inner_margin(egui::Margin::symmetric(5.0, 1.0))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(if self.cfg.printer_name.is_empty() { "Universal".to_string() } else { self.cfg.printer_name.chars().take(24).collect::<String>() })
                                            .color(pal.accent).size(10.5).strong(),
                                    );
                                });
                        });
                        ui.label(RichText::new(format!("{} {}", if en { "By" } else { "Oleh" }, APP_AUTHOR)).color(pal.muted).size(10.0));
                    });

                    ui.add_space(14.0);

                    let (pill_txt, pill_bg, pill_border, pill_fg, pill_tip) = if self.is_scanning {
                        (
                            "● Scanner: Sedang Scan...".to_string(),
                            if self.cfg.ui_theme == "dark" { Color32::from_rgb(24, 46, 82) } else { Color32::from_rgb(239, 246, 255) },
                            Color32::from_rgb(59, 130, 246),
                            if self.cfg.ui_theme == "dark" { Color32::from_rgb(147, 197, 253) } else { Color32::from_rgb(30, 64, 175) },
                            "Scanner sedang memindai dokumen",
                        )
                    } else if let Some(s) = self.active_scanner() {
                        (
                            format!("● Scanner: Aktif ({})", s.host),
                            if self.cfg.ui_theme == "dark" { Color32::from_rgb(20, 56, 36) } else { Color32::from_rgb(238, 250, 242) },
                            Color32::from_rgb(34, 197, 94),
                            if self.cfg.ui_theme == "dark" { Color32::from_rgb(134, 239, 172) } else { Color32::from_rgb(20, 83, 45) },
                            "Scanner USB/Network aktif & siap F2 (klik untuk cek ulang)",
                        )
                    } else if self.is_checking_scanner {
                        (
                            "● Scanner: Memeriksa...".to_string(),
                            if self.cfg.ui_theme == "dark" { Color32::from_rgb(66, 46, 16) } else { Color32::from_rgb(255, 251, 235) },
                            Color32::from_rgb(245, 158, 11),
                            if self.cfg.ui_theme == "dark" { Color32::from_rgb(253, 230, 138) } else { Color32::from_rgb(146, 64, 14) },
                            "Sedang memeriksa scanner USB dan jaringan...",
                        )
                    } else {
                        (
                            "● Scanner: Belum Aktif".to_string(),
                            if self.cfg.ui_theme == "dark" { Color32::from_rgb(72, 24, 24) } else { Color32::from_rgb(254, 242, 242) },
                            Color32::from_rgb(239, 68, 68),
                            if self.cfg.ui_theme == "dark" { Color32::from_rgb(254, 202, 202) } else { Color32::from_rgb(153, 27, 27) },
                            "Scanner belum aktif/offline (klik untuk cek ulang)",
                        )
                    };
                    if ui
                        .add(
                            egui::Button::new(RichText::new(pill_txt).color(pill_fg).size(11.5).strong())
                                .fill(pill_bg)
                                .stroke(Stroke::new(1.0_f32, pill_border))
                                .rounding(Rounding::same(pal.rounding)),
                        )
                        .on_hover_text(pill_tip)
                        .clicked()
                    {
                        self.refresh_devices(ctx.clone(), false);
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add(
                                egui::Button::new(RichText::new("Reset").color(pal.btn_fg).size(12.0))
                                    .fill(pal.btn_bg)
                                    .stroke(Stroke::new(1.5_f32, pal.panel_divider))
                                    .rounding(Rounding::same(pal.rounding)),
                            )
                            .on_hover_text("Bersihkan slot kartu depan untuk pelanggan berikutnya")
                            .clicked()
                        {
                            self.front_a = FrontCardState::default();
                            self.front_b = FrontCardState::default();
                            self.active_slot = FrontSlot::A;
                            self.textures_need_sync = true;
                            self.set_status("Slot pelanggan dibersihkan — siap pelanggan berikutnya.", false);
                        }

                        let (set_bg, set_fg, set_border) = if self.settings_open {
                            (pal.accent_soft, pal.accent, pal.accent)
                        } else {
                            (pal.btn_bg, pal.btn_fg, pal.border)
                        };
                        if ui
                            .add(
                                egui::Button::new(RichText::new(if en { "Settings" } else { "Pengaturan" }).color(set_fg).size(12.0).strong())
                                    .fill(set_bg)
                                    .stroke(Stroke::new(1.0_f32, set_border))
                                    .rounding(Rounding::same(pal.rounding)),
                            )
                            .on_hover_text("Buka pengaturan Scanner Network, Filter Monokrom, dan Printer")
                            .clicked()
                        {
                            self.settings_open = !self.settings_open;
                            if self.settings_open {
                                self.sec_scanner_open = false;
                                self.sec_filter_open = false;
                                self.sec_printer_open = false;
                            }
                        }

                        let (guide_bg, guide_fg, guide_border) = if self.guide_open {
                            (pal.accent_soft, pal.accent, pal.accent)
                        } else {
                            (pal.btn_bg, pal.btn_fg, pal.border)
                        };
                        if ui
                            .add(
                                egui::Button::new(RichText::new(if en { "Guide" } else { "Panduan" }).color(guide_fg).size(12.0).strong())
                                    .fill(guide_bg)
                                    .stroke(Stroke::new(1.0_f32, guide_border))
                                    .rounding(Rounding::same(pal.rounding)),
                            )
                            .on_hover_text("Buka panduan cepat cara penggunaan aplikasi")
                            .clicked()
                        {
                            self.guide_open = !self.guide_open;
                        }

                        ui.add_space(6.0);
                        ui.separator();
                        ui.add_space(4.0);

                        // Language Switcher: EN | ID (RTL order -> ID | EN visually)
                        for (lk, ll) in [("en", "EN"), ("id", "ID")] {
                            let active = self.cfg.ui_lang.eq_ignore_ascii_case(lk);
                            let (bg, fg, brd) = if active { (pal.accent, Color32::WHITE, pal.accent) } else { (pal.btn_bg, pal.btn_fg, pal.border) };
                            if ui.add(egui::Button::new(RichText::new(ll).color(fg).size(11.0).strong()).fill(bg).stroke(Stroke::new(1.0_f32, brd)).rounding(Rounding::same(pal.rounding))).clicked() {
                                self.cfg.ui_lang = lk.to_string();
                                self.cfg.save();
                            }
                        }
                        ui.label(RichText::new(if en { "Lang:" } else { "Bahasa:" }).color(pal.muted).size(11.0));
                        ui.add_space(4.0);
                        ui.separator();
                        ui.add_space(4.0);

                        // Theme Switcher
                        let t_items = if en { [("classic", "Classic"), ("dark", "Dark"), ("light", "Light")] } else { [("classic", "Klasik"), ("dark", "Malam"), ("light", "Terang")] };
                        for (key, lbl) in t_items {
                            let active = self.cfg.ui_theme == key;
                            let (bg, fg, brd) = if active { (pal.accent, Color32::WHITE, pal.accent) } else { (pal.btn_bg, pal.btn_fg, pal.border) };
                            if ui.add(egui::Button::new(RichText::new(lbl).color(fg).size(11.0).strong()).fill(bg).stroke(Stroke::new(1.0_f32, brd)).rounding(Rounding::same(pal.rounding))).clicked() {
                                self.cfg.ui_theme = key.to_string();
                                self.cfg.save();
                                self.apply_theme(ctx);
                            }
                        }
                        ui.label(RichText::new(if en { "Theme:" } else { "Tema:" }).color(pal.muted).size(11.0));
                    });
                });
            });
    }

    fn draw_settings_drawer(&mut self, ctx: &egui::Context) {
        if !self.settings_open {
            return;
        }
        let pal = self.palette();
        let en = self.is_en();
        egui::SidePanel::right("settings_drawer")
            .exact_width(360.0)
            .resizable(false)
            .frame(
                egui::Frame::none()
                    .fill(pal.header_bg)
                    .stroke(Stroke::new(1.5_f32, pal.panel_divider))
                    .inner_margin(egui::Margin::same(12.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let en = self.is_en();
                    ui.label(RichText::new(if en { "SCANNER & PRINTER SETTINGS" } else { "PENGATURAN SCANNER & PRINTER" }).color(pal.text).size(12.0).strong());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button(if en { "Close" } else { "Tutup" }).clicked() {
                            self.settings_open = false;
                        }
                    });
                });
                ui.add_space(6.0);
                ui.separator();
                ui.add_space(6.0);
                egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
                    self.draw_settings_accordion(ui, ctx);
                    ui.add_space(10.0);
                    egui::Frame::none()
                        .fill(pal.card_bg)
                        .stroke(Stroke::new(1.0_f32, pal.border))
                        .rounding(Rounding::same(pal.rounding))
                        .inner_margin(egui::Margin::same(10.0))
                        .show(ui, |ui| {
                            if ui
                                .checkbox(
                                    &mut self.cfg.show_guide_on_startup,
                                    RichText::new(if en { "Show quick guide on startup" } else { "Tampilkan panduan saat aplikasi dibuka" })
                                        .color(pal.text)
                                        .size(12.0),
                                )
                                .changed()
                            {
                                self.cfg.save();
                            }
                            ui.label(
                                RichText::new(if en { "You can also open the guide anytime from the Guide button above." } else { "Panduan juga bisa dibuka kapan saja lewat tombol Panduan di atas." })
                                    .color(pal.muted)
                                    .size(11.0),
                            );
                        });
                });
            });
    }

    fn draw_statusbar(&self, ctx: &egui::Context) {
        let pal = self.palette();
        egui::TopBottomPanel::bottom("status_bar")
            .frame(
                egui::Frame::none()
                    .fill(pal.header_bg)
                    .stroke(Stroke::new(1.5_f32, pal.panel_divider))
                    .inner_margin(egui::Margin::symmetric(12.0, 5.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let (dot_col, txt_col) = if self.status_error {
                        (Color32::from_rgb(220, 38, 38), Color32::from_rgb(220, 38, 38))
                    } else {
                        (Color32::from_rgb(22, 163, 74), pal.text)
                    };
                    if self.is_scanning || self.is_printing {
                        ui.spinner();
                    } else {
                        ui.label(RichText::new("●").color(dot_col).size(10.0));
                    }
                    ui.label(RichText::new(&self.status_msg).color(txt_col).size(11.5));
                    let en = self.is_en();
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new(format!("{}  •  {}", APP_VERSION, APP_AUTHOR)).color(pal.accent).size(10.8).strong());
                        ui.label(RichText::new("|").color(pal.border).size(11.0));
                        ui.label(RichText::new(if en { "F2: Scan  •  Drag & Drop: Image  •  Ctrl+P: Print" } else { "F2: Scan  •  Drag & Drop: Gambar  •  Ctrl+P: Cetak" }).color(pal.muted).size(11.0));
                    });
                });
            });
    }

    fn card_frame(&self) -> egui::Frame {
        let pal = self.palette();
        egui::Frame::none()
            .fill(pal.card_bg)
            .stroke(Stroke::new(1.5_f32, pal.panel_divider))
            .rounding(Rounding::same(pal.rounding))
            .inner_margin(egui::Margin::same(10.0))
    }

    fn draw_front_slot_card(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, slot: FrontSlot) {
        let pal = self.palette();
        let is_active = self.active_slot == slot;
        let en = self.is_en();
        let title = if self.cfg.package_mode == "single" {
            if en { "Front Card" } else { "Kartu Depan" }
        } else if slot == FrontSlot::A {
            if en { "Card A — Left Column (5×)" } else { "Kartu A — Kolom Kiri (5×)" }
        } else {
            if en { "Card B — Right Column (5×)" } else { "Kartu B — Kolom Kanan (5×)" }
        };

        let is_dragging_files = ctx.input(|i| !i.raw.hovered_files.is_empty());
        let ptr_pos = ctx.input(|i| i.pointer.hover_pos().or(i.pointer.latest_pos()));
        let prev_slot_rect = match slot {
            FrontSlot::A => self.front_a_rect,
            FrontSlot::B => self.front_b_rect,
        };
        let is_drop_hovered = is_dragging_files
            && (self.cfg.package_mode == "single"
                || ptr_pos.zip(prev_slot_rect).map(|(p, r)| r.contains(p)).unwrap_or(false));

        let border = if is_drop_hovered {
            Stroke::new(2.5_f32, pal.accent)
        } else if is_active && self.cfg.package_mode == "double" {
            Stroke::new(1.5_f32, pal.accent)
        } else {
            Stroke::new(1.0_f32, pal.border)
        };

        let frame_resp = egui::Frame::none()
            .fill(if is_drop_hovered { pal.accent_soft } else { pal.card_bg })
            .stroke(border)
            .rounding(Rounding::same(pal.rounding))
            .inner_margin(egui::Margin::same(8.0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let lbl_col = if is_active && self.cfg.package_mode == "double" {
                        pal.accent
                    } else {
                        pal.text
                    };
                    if ui
                        .add(
                            egui::Button::new(RichText::new(title).color(lbl_col).strong().size(12.0))
                                .fill(Color32::TRANSPARENT)
                                .stroke(Stroke::NONE),
                        )
                        .clicked()
                    {
                        self.active_slot = slot;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let has_img = match slot {
                            FrontSlot::A => self.front_a.raw.is_some(),
                            FrontSlot::B => self.front_b.raw.is_some(),
                        };
                        if has_img && ui.small_button(if en { "Clear" } else { "Hapus" }).clicked() {
                            *self.slot_mut(slot) = FrontCardState::default();
                            self.textures_need_sync = true;
                        }
                        if self.cfg.package_mode == "double"
                            && ui.add_enabled(!self.is_scanning, egui::Button::new("Scan").small()).clicked()
                        {
                            self.active_slot = slot;
                            self.trigger_scan(ctx.clone(), Some(CropTarget::Front(slot)));
                        }
                        if self.cfg.package_mode == "double"
                            && slot == FrontSlot::B
                            && self.front_a.raw.is_some()
                            && ui.small_button(if en { "Copy A→B" } else { "Salin A→B" }).clicked()
                        {
                            self.front_b.raw = self.front_a.raw.clone();
                            self.front_b.cropped = self.front_a.cropped.clone();
                            self.front_b.filtered = self.front_a.filtered.clone();
                            self.front_b.scan_meta = self.front_a.scan_meta;
                            self.textures_need_sync = true;
                            self.set_status("Kartu A disalin ke Kartu B.", false);
                        }
                    });
                });

                ui.add_space(4.0);

                // Exact 8.6 x 5.6 cm (CARD_RATIO) aspect ratio — never stretched/gepeng!
                let avail_w = ui.available_width();
                let max_h = 192.0_f32;
                let thumb_w = avail_w.min(max_h * CARD_RATIO).max(120.0);
                let thumb_h = thumb_w / CARD_RATIO;
                let side_pad = ((avail_w - thumb_w) * 0.5).max(0.0);

                let resp = ui
                    .horizontal(|ui| {
                        if side_pad > 0.5 {
                            ui.add_space(side_pad);
                        }
                        let (rect, resp) = ui.allocate_exact_size(Vec2::new(thumb_w, thumb_h), egui::Sense::click());
                        let tex_opt = match slot {
                            FrontSlot::A => self.front_a.tex.as_ref(),
                            FrontSlot::B => self.front_b.tex.as_ref(),
                        };
                        if let Some(tex) = tex_opt {
                            ui.painter().image(
                                tex.id(),
                                rect,
                                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                Color32::WHITE,
                            );
                            ui.painter().rect_stroke(rect, pal.rounding, Stroke::new(1.0_f32, pal.border));
                        } else {
                            ui.painter().rect_filled(rect, pal.rounding, pal.sidebar_bg);
                            ui.painter().rect_stroke(rect, pal.rounding, Stroke::new(1.0_f32, pal.border));
                            ui.painter().text(
                                rect.center(),
                                egui::Align2::CENTER_CENTER,
                                if en { "No image yet\nPress F2, Choose File,\nor Drag & Drop here" } else { "Belum ada gambar\nTekan F2, Pilih File,\natau Tarik & Lepas (Drag & Drop)" },
                                egui::FontId::proportional(11.2),
                                pal.muted,
                            );
                        }
                        if is_drop_hovered {
                            ui.painter().rect_filled(
                                rect,
                                pal.rounding,
                                Color32::from_rgba_unmultiplied(pal.accent.r(), pal.accent.g(), pal.accent.b(), 205),
                            );
                            let drop_txt = if self.cfg.package_mode == "single" {
                                if en { "Drop image here" } else { "Lepaskan gambar di sini" }
                            } else if slot == FrontSlot::A {
                                if en { "Drop image into Card A" } else { "Lepaskan gambar ke Kartu A" }
                            } else {
                                if en { "Drop image into Card B" } else { "Lepaskan gambar ke Kartu B" }
                            };
                            ui.painter().text(
                                rect.center(),
                                egui::Align2::CENTER_CENTER,
                                drop_txt,
                                egui::FontId::proportional(13.0),
                                Color32::WHITE,
                            );
                        }
                        resp
                    })
                    .inner;

                if resp.clicked() {
                    self.active_slot = slot;
                    let raw_opt = match slot {
                        FrontSlot::A => (self.front_a.raw.clone(), self.front_a.scan_meta),
                        FrontSlot::B => (self.front_b.raw.clone(), self.front_b.scan_meta),
                    };
                    if let (Some(raw), meta) = raw_opt {
                        let lbl = if slot == FrontSlot::A { "Kartu A" } else { "Kartu B" };
                        self.crop_modal = Some(CropModal::new(
                            CropTarget::Front(slot),
                            format!("Edit & Luruskan {lbl} (8,6 × 5,6 cm)"),
                            raw,
                            meta,
                        ));
                    } else {
                        self.upload_front_file(slot);
                    }
                }

                ui.add_space(6.0);
                let btn_w = ((ui.available_width() - 8.0) / 2.0).max(90.0);
                ui.horizontal(|ui| {
                    if ui.add_sized([btn_w, 26.0], egui::Button::new(if en { "Choose File" } else { "Pilih File" })).clicked() {
                        self.active_slot = slot;
                        self.upload_front_file(slot);
                    }
                    let has_raw = match slot {
                        FrontSlot::A => self.front_a.raw.is_some(),
                        FrontSlot::B => self.front_b.raw.is_some(),
                    };
                    if ui.add_enabled(has_raw, egui::Button::new("Edit / Crop").min_size(Vec2::new(btn_w, 26.0))).clicked() {
                        self.active_slot = slot;
                        let raw_opt = match slot {
                            FrontSlot::A => (self.front_a.raw.clone(), self.front_a.scan_meta),
                            FrontSlot::B => (self.front_b.raw.clone(), self.front_b.scan_meta),
                        };
                        if let (Some(raw), meta) = raw_opt {
                            let lbl = if slot == FrontSlot::A { "Kartu A" } else { "Kartu B" };
                            self.crop_modal = Some(CropModal::new(
                                CropTarget::Front(slot),
                                format!("Edit & Luruskan {lbl} (8,6 × 5,6 cm)"),
                                raw,
                                meta,
                            ));
                        }
                    }
                });

            });
        match slot {
            FrontSlot::A => self.front_a_rect = Some(frame_resp.response.rect),
            FrontSlot::B => self.front_b_rect = Some(frame_resp.response.rect),
        }
    }
    fn draw_sidebar(&mut self, ctx: &egui::Context) {
        let pal = self.palette();
        let en = self.is_en();
        egui::SidePanel::left("left_sidebar")
            .exact_width(365.0)
            .resizable(false)
            .frame(
                egui::Frame::none()
                    .fill(pal.sidebar_bg)
                    .stroke(Stroke::new(1.5_f32, pal.panel_divider))
                    .inner_margin(egui::Margin::same(0.0)),
            )
            .show(ctx, |ui| {
                // Docked bottom print CTA bar
                egui::TopBottomPanel::bottom("sidebar_bottom_cta")
                    .frame(
                        egui::Frame::none()
                            .fill(pal.bottom_bar_bg)
                            .stroke(Stroke::new(1.5_f32, pal.panel_divider))
                            .inner_margin(egui::Margin::same(12.0)),
                    )
                    .show_inside(ui, |ui| {
                        let en = self.is_en();
                        let combo_w = ui.available_width();
                        egui::ComboBox::from_id_salt("cmb_printer_quick")
                            .width(combo_w)
                            .selected_text(if self.cfg.printer_name.is_empty() {
                                if en { "Select Printer..." } else { "Pilih Printer..." }
                            } else {
                                &self.cfg.printer_name
                            })
                            .show_ui(ui, |ui| {
                                for p in self.printers.clone() {
                                    if ui.selectable_label(self.cfg.printer_name == p, &p).clicked() {
                                        self.cfg.printer_name = p;
                                        self.custom_devmode = None;
                                        self.printer_can_duplex = printer_supports_duplex(&self.cfg.printer_name);
                                        self.cfg.save();
                                    }
                                }
                            });
                        ui.add_space(6.0);
                        let print_lbl = match self.cfg.print_mode.as_str() {
                            "front_only" => if en { "Print Front Only (Ctrl+P)" } else { "Cetak Depan (Ctrl+P)" },
                            "back_only" => if en { "Print Back Only (Ctrl+P)" } else { "Cetak Belakang (Ctrl+P)" },
                            _ => {
                                if self.printer_can_duplex {
                                    if en { "Print Auto-Duplex (Ctrl+P)" } else { "Cetak Auto-Duplex (Ctrl+P)" }
                                } else {
                                    if en { "Print Manual Duplex (Ctrl+P)" } else { "Cetak Manual Duplex (Ctrl+P)" }
                                }
                            }
                        };
                        let btn_w = ui.available_width();
                        if ui
                            .add_enabled_ui(!self.is_printing, |ui| {
                                ui.add_sized(
                                    [btn_w, 36.0],
                                    egui::Button::new(
                                        RichText::new(if self.is_printing { if en { "Printing..." } else { "Mencetak..." } } else { print_lbl })
                                            .color(Color32::WHITE)
                                            .size(13.0)
                                            .strong(),
                                    )
                                    .fill(pal.cta_bg)
                                    .rounding(Rounding::same(pal.rounding)),
                                )
                            })
                            .inner
                            .clicked()
                        {
                            self.trigger_print(ctx.clone());
                        }

                    });

                // Scrollable inspector sections
                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::none()
                            .fill(pal.sidebar_bg)
                            .inner_margin(egui::Margin::same(12.0)),
                    )
                    .show_inside(ui, |ui| {
                        {
                            // SECTION: MODE CETAK
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(if en { "PRINT MODE" } else { "MODE CETAK" }).size(11.0).strong().color(pal.muted));

                            });
                            ui.add_space(5.0);
                            let half_w = (ui.available_width() - 6.0) * 0.5;
                            ui.horizontal(|ui| {
                                let is_single = self.cfg.package_mode == "single";
                                let (b1_bg, b1_fg) = if is_single { (pal.accent, Color32::WHITE) } else { (pal.btn_bg, pal.btn_fg) };
                                if ui
                                    .add_sized(
                                        [half_w, 28.0],
                                        egui::Button::new(RichText::new(if en { "1 Card" } else { "1 Kartu" }).color(b1_fg).size(12.0).strong())
                                            .fill(b1_bg)
                                            .stroke(Stroke::new(1.5_f32, pal.panel_divider))
                                            .rounding(Rounding::same(pal.rounding)),
                                    )
                                    .clicked()
                                {
                                    self.cfg.package_mode = "single".into();
                                    self.active_slot = FrontSlot::A;
                                    self.cfg.save();
                                }
                                let (b2_bg, b2_fg) = if !is_single { (pal.accent, Color32::WHITE) } else { (pal.btn_bg, pal.btn_fg) };
                                if ui
                                    .add_sized(
                                        [half_w, 28.0],
                                        egui::Button::new(RichText::new(if en { "2 Cards" } else { "2 Kartu" }).color(b2_fg).size(12.0).strong())
                                            .fill(b2_bg)
                                            .stroke(Stroke::new(1.5_f32, pal.panel_divider))
                                            .rounding(Rounding::same(pal.rounding)),
                                    )
                                    .clicked()
                                {
                                    self.cfg.package_mode = "double".into();
                                    self.cfg.save();
                                }
                            });

                            ui.add_space(10.0);
                            ui.separator();
                            ui.add_space(8.0);

                            // SECTION: KARTU SISI DEPAN
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(if en { "FRONT ID CARD" } else { "KARTU SISI DEPAN" }).size(11.0).strong().color(pal.muted));

                            });
                            ui.add_space(6.0);

                            let scan_btn_w = ui.available_width();
                            let scan_lbl = if self.is_scanning {
                                if en { "Scanning..." } else { "Memindai dari Scanner..." }
                            } else if self.cfg.package_mode == "double" {
                                if en { "Scan 2 Cards at Once (F2)" } else { "Scan 2 Kartu Sekaligus (F2)" }
                            } else {
                                if en { "Scan Front Card (F2)" } else { "Scan Kartu Depan (F2)" }
                            };
                            if ui
                                .add_enabled_ui(!self.is_scanning, |ui| {
                                    ui.add_sized(
                                        [scan_btn_w, 34.0],
                                        egui::Button::new(RichText::new(scan_lbl).color(Color32::WHITE).size(13.0).strong())
                                            .fill(pal.accent)
                                            .rounding(Rounding::same(pal.rounding)),
                                    )
                                })
                                .inner
                                .clicked()
                            {
                                self.trigger_scan(ctx.clone(), None);
                            }

                            ui.add_space(6.0);
                            self.draw_front_slot_card(ui, ctx, FrontSlot::A);
                            if self.cfg.package_mode == "double" {
                                ui.add_space(6.0);
                                self.draw_front_slot_card(ui, ctx, FrontSlot::B);
                            }

                            ui.add_space(10.0);
                            ui.separator();
                            ui.add_space(8.0);

                            // SECTION: PRESET SISI BELAKANG
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(if en { "BACK SIDE PRESETS" } else { "PRESET SISI BELAKANG" }).size(11.0).strong().color(pal.muted));
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                RichText::new(if en { "+ Add Preset" } else { "+ Tambah Preset" }).color(pal.accent).size(11.0).strong(),
                                            )
                                            .fill(Color32::TRANSPARENT)
                                            .stroke(Stroke::NONE),
                                        )
                                        .clicked()
                                    {
                                        self.add_preset_modal = Some(AddPresetModal {
                                            name: "Belakang KTP".into(),
                                            raw_src: None,
                                            cropped: None,
                                            tex: None,
                                            tex_dirty: false,
                                        });
                                    }
                                });
                            });

                            if self.cfg.package_mode == "double" {
                                ui.add_space(4.0);
                                ui.horizontal(|ui| {
                                    if ui.selectable_label(self.active_back_tab == FrontSlot::B, if en { "Back B (Pg.2 Left)" } else { "Belakang B (Kiri Hal.2)" }).clicked() {
                                        self.active_back_tab = FrontSlot::B;
                                    }
                                    if ui.selectable_label(self.active_back_tab == FrontSlot::A, if en { "Back A (Pg.2 Right)" } else { "Belakang A (Kanan Hal.2)" }).clicked() {
                                        self.active_back_tab = FrontSlot::A;
                                    }
                                });
                            }

                            ui.add_space(5.0);
                            let cur_sel = if self.cfg.package_mode == "single" || self.active_back_tab == FrontSlot::A {
                                self.cfg.selected_back_a.clone()
                            } else {
                                self.cfg.selected_back_b.clone()
                            };

                            egui::ScrollArea::vertical().id_salt("back_presets_scroll").auto_shrink([false; 2]).show(ui, |ui| {
                            if self.cfg.presets.is_empty() {
                                ui.label(
                                    RichText::new(if en { "No back side presets yet. Click '+ Add Preset' to save one." } else { "Belum ada preset sisi belakang. Klik '+ Tambah Preset' untuk menyimpan." })
                                        .size(11.5)
                                        .color(pal.muted),
                                );
                            } else {
                                let presets_clone = self.cfg.presets.clone();
                                let def_id = self.cfg.default_back_id.clone();
                                for p in presets_clone {
                                    let is_sel = cur_sel.as_deref() == Some(p.id.as_str());
                                    let is_def = def_id.as_deref() == Some(p.id.as_str());
                                    let bg = if is_sel { pal.accent_soft } else { pal.card_bg };
                                    let stroke = if is_sel {
                                        Stroke::new(1.2_f32, pal.accent)
                                    } else {
                                        Stroke::new(1.0_f32, pal.border)
                                    };
                                    let mut sub_btn_clicked = false;
                                    let mut sub_btn_hovered = false;
                                    let card_resp = egui::Frame::none()
                                        .fill(bg)
                                        .stroke(stroke)
                                        .rounding(Rounding::same(pal.rounding))
                                        .inner_margin(egui::Margin::same(6.0))
                                        .show(ui, |ui| {
                                            ui.set_min_width((ui.available_width() - 2.0).max(120.0));
                                            ui.horizontal(|ui| {
                                                if let Some(tex) = self.preset_tex.get(&p.id) {
                                                    let (r, _) = ui.allocate_exact_size(Vec2::new(56.0, 36.0), egui::Sense::hover());
                                                    ui.painter().image(
                                                        tex.id(),
                                                        r,
                                                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                                        Color32::WHITE,
                                                    );
                                                }
                                                ui.vertical(|ui| {
                                                    let lbl = if is_def { format!("★ {}", p.name) } else { p.name.clone() };
                                                    let name_col = if is_sel { pal.accent } else { pal.text };
                                                    ui.label(RichText::new(lbl).color(name_col).strong().size(12.0));
                                                    ui.add_space(2.0);
                                                    ui.horizontal(|ui| {
                                                        if !is_def {
                                                            let def_resp = ui.small_button(if en { "Set Default" } else { "Jadikan Default" });
                                                            if def_resp.hovered() { sub_btn_hovered = true; }
                                                            if def_resp.clicked() {
                                                                sub_btn_clicked = true;
                                                                self.cfg.default_back_id = Some(p.id.clone());
                                                                if let Some(pos) = self.cfg.presets.iter().position(|x| x.id == p.id) {
                                                                    if pos > 0 {
                                                                        let item = self.cfg.presets.remove(pos);
                                                                        self.cfg.presets.insert(0, item);
                                                                    }
                                                                }
                                                                self.cfg.save();
                                                            }
                                                        }
                                                        let del_resp = ui.small_button(if en { "Delete" } else { "Hapus" });
                                                        if del_resp.hovered() { sub_btn_hovered = true; }
                                                        if del_resp.clicked() {
                                                            sub_btn_clicked = true;
                                                            self.confirm_delete_preset = Some(p.id.clone());
                                                        }
                                                    });
                                                });
                                            });
                                        });
                                    let card_rect = card_resp.response.rect;
                                    if ui.rect_contains_pointer(card_rect) && !sub_btn_hovered {
                                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                        if !is_sel {
                                            ui.painter().rect_stroke(
                                                card_rect,
                                                Rounding::same(pal.rounding),
                                                Stroke::new(1.5_f32, pal.accent),
                                            );
                                        }
                                        if !sub_btn_clicked && ui.input(|i| i.pointer.primary_clicked()) {
                                            if self.cfg.package_mode == "single" || self.active_back_tab == FrontSlot::A {
                                                self.cfg.selected_back_a = Some(p.id.clone());
                                            } else {
                                                self.cfg.selected_back_b = Some(p.id.clone());
                                            }
                                            self.cfg.save();
                                        }
                                    }
                                    ui.add_space(4.0);
                                }
                            }
                            });
                        }
                    });
            });
    }
    fn draw_settings_accordion(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let pal_acc = self.palette();
        let en = self.is_en();
        self.card_frame().show(ui, |ui| {
            let acc_w = ui.available_width();
            if ui
                .add_sized(
                    [acc_w, 30.0],
                    egui::Button::new(
                        RichText::new(if self.sec_scanner_open {
                            if en { "▼ Scanner Settings (USB & Network)" } else { "▼ Pengaturan Scanner (USB & Network)" }
                        } else {
                            if en { "▶ Scanner Settings (USB & Network)" } else { "▶ Pengaturan Scanner (USB & Network)" }
                        })
                        .color(Color32::WHITE)
                        .strong()
                        .size(12.0),
                    )
                    .fill(pal_acc.accent)
                    .stroke(Stroke::NONE)
                    .rounding(Rounding::same(pal_acc.rounding)),
                )
                .clicked()
            {
                self.sec_scanner_open = !self.sec_scanner_open;
            }
            if self.sec_scanner_open {
                ui.add_space(4.0);
                let (st_text, st_bg, st_border, st_fg) = if self.is_scanning {
                    (
                        "● Status Scanner: SEDANG SCAN...".to_string(),
                        Color32::from_rgb(239, 246, 255),
                        Color32::from_rgb(147, 197, 253),
                        Color32::from_rgb(29, 78, 216),
                    )
                } else if let Some(s) = self.active_scanner() {
                    (
                        format!("● Status Scanner: AKTIF ({}) — Siap F2", s.host),
                        Color32::from_rgb(236, 253, 245),
                        Color32::from_rgb(110, 231, 183),
                        Color32::from_rgb(6, 95, 70),
                    )
                } else if self.is_checking_scanner {
                    (
                        "● Status Scanner: Memeriksa USB & Network...".to_string(),
                        Color32::from_rgb(255, 251, 235),
                        Color32::from_rgb(252, 211, 77),
                        Color32::from_rgb(146, 64, 14),
                    )
                } else {
                    (
                        "● Status Scanner: BELUM AKTIF / OFFLINE".to_string(),
                        Color32::from_rgb(254, 242, 242),
                        Color32::from_rgb(252, 165, 165),
                        Color32::from_rgb(153, 27, 27),
                    )
                };
                egui::Frame::none()
                    .fill(st_bg)
                    .stroke(Stroke::new(1.0_f32, st_border))
                    .rounding(Rounding::same(6.0))
                    .inner_margin(egui::Margin::symmetric(8.0, 5.0))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.label(RichText::new(st_text).color(st_fg).size(11.5).strong());
                    });
                ui.add_space(6.0);
                let cur_label = if self.cfg.scanner_device_id.is_empty() {
                    "Otomatis (USB / Network)".to_string()
                } else {
                    self.scanners
                        .iter()
                        .find(|s| s.id == self.cfg.scanner_device_id)
                        .map(|s| s.name.clone())
                        .unwrap_or_else(|| "Otomatis (USB / Network)".to_string())
                };
                ui.horizontal(|ui| {
                    egui::ComboBox::from_id_salt("cmb_scanner")
                        .width(235.0)
                        .selected_text(cur_label)
                        .show_ui(ui, |ui| {
                            if ui
                                .selectable_label(self.cfg.scanner_device_id.is_empty(), "Otomatis (USB / Network)")
                                .clicked()
                            {
                                self.cfg.scanner_device_id.clear();
                                self.cfg.save();
                            }
                            for s in self.scanners.clone() {
                                if ui.selectable_label(self.cfg.scanner_device_id == s.id, &s.name).clicked() {
                                    self.cfg.scanner_device_id = s.id;
                                    self.cfg.scanner_network_ip = s.host;
                                    self.cfg.save();
                                }
                            }
                        });
                    if ui.button("Refresh").clicked() {
                        self.refresh_devices(ctx.clone(), false);
                    }
                });

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label("IP Network:");
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut self.cfg.scanner_network_ip)
                            .desired_width(160.0)
                            .hint_text("192.168.1.5"),
                    );
                    if r.lost_focus() {
                        self.cfg.save();
                    }
                    if ui.button(if en { "Check IP" } else { "Cek IP" }).clicked() {
                        self.cfg.save();
                        self.refresh_devices(ctx.clone(), false);
                    }
                });

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(if en { "Corner X (mm):" } else { "Pojok X (mm):" });
                    if ui.add(egui::DragValue::new(&mut self.cfg.scan_gap_x).speed(0.1).range(0.0..=50.0)).changed() {
                        self.cfg.save();
                    }
                    ui.label("Y (mm):");
                    if ui.add(egui::DragValue::new(&mut self.cfg.scan_gap_y).speed(0.1).range(0.0..=50.0)).changed() {
                        self.cfg.save();
                    }
                });

                ui.horizontal(|ui| {
                    ui.label(if en { "Orientation:" } else { "Orientasi:" });
                    let orient_lbl = match self.cfg.scan_orientation.as_str() {
                        "portrait" => "Berdiri (Portrait)",
                        "a4" => "Penuh A4",
                        _ => "Mendatar (Landscape)",
                    };
                    egui::ComboBox::from_id_salt("cmb_orient")
                        .selected_text(orient_lbl)
                        .show_ui(ui, |ui| {
                            for (k, v) in [
                                ("landscape", "Mendatar (Landscape)"),
                                ("portrait", "Berdiri (Portrait)"),
                                ("a4", "Penuh A4"),
                            ] {
                                if ui.selectable_label(self.cfg.scan_orientation == k, v).clicked() {
                                    self.cfg.scan_orientation = k.into();
                                    self.cfg.save();
                                }
                            }
                        });
                });

                ui.horizontal(|ui| {
                    ui.label(if en { "Scan Mode:" } else { "Mode Scan:" });
                    let col_lbl = if self.cfg.scan_color_mode == "gray" { "Abu-abu (Grayscale)" } else { "Warna (RGB)" };
                    egui::ComboBox::from_id_salt("cmb_scan_color")
                        .selected_text(col_lbl)
                        .show_ui(ui, |ui| {
                            for (k, v) in [("color", "Warna (RGB)"), ("gray", "Abu-abu (Grayscale)")] {
                                if ui.selectable_label(self.cfg.scan_color_mode == k, v).clicked() {
                                    self.cfg.scan_color_mode = k.into();
                                    self.cfg.save();
                                }
                            }
                        });
                });

                if ui.checkbox(&mut self.cfg.scan_auto_crop_modal, if en { "Auto-open Edit/Crop after scan" } else { "Buka Edit/Crop otomatis setelah scan" }).changed() {
                    self.cfg.save();
                }
            }

            ui.separator();

            if ui
                .add_sized(
                    [acc_w, 30.0],
                    egui::Button::new(
                        RichText::new(if self.sec_filter_open { if en { "▼ Print Filter & Sharpness" } else { "▼ Filter & Ketajaman Cetak" } } else { if en { "▶ Print Filter & Sharpness" } else { "▶ Filter & Ketajaman Cetak" } })
                            .color(Color32::WHITE)
                            .strong()
                            .size(12.0),
                    )
                    .fill(pal_acc.accent)
                    .stroke(Stroke::NONE)
                    .rounding(Rounding::same(pal_acc.rounding)),
                )
                .clicked()
            {
                self.sec_filter_open = !self.sec_filter_open;
            }
            if self.sec_filter_open {
                ui.add_space(4.0);
                let mut filter_changed = false;
                ui.horizontal_wrapped(|ui| {
                    for (k, lbl) in [
                        ("eco_text", "Hemat Tinta"),
                        ("ktp_clean", "KTP Bersih"),
                        ("faded", "Pudar"),
                        ("clean", "Halus"),
                        ("original", "Asli"),
                    ] {
                        if ui.selectable_label(self.cfg.filter_preset == k, lbl).clicked() {
                            self.cfg.apply_filter_preset(k);
                            filter_changed = true;
                        }
                    }
                });
                let filter_desc = match self.cfg.filter_preset.as_str() {
                    "eco_text" => "Putihkan latar jadi 0% tinta & tajamkan teks/QR — paling hemat tinta & jelas.",
                    "ktp_clean" => "Hapus latar biru/motif KTP jadi putih bersih, teks & wajah tetap kontras.",
                    "faded" => "Pertegas teks tipis/pudar sambil tetap menahan latar tetap bersih.",
                    "clean" => "Gradasi abu-abu halus untuk foto/dokumen bernuansa lembut.",
                    _ => "Tanpa penyesuaian filter tambahan (asli hasil scan).",
                };
                ui.label(RichText::new(filter_desc).size(10.5).color(self.palette().muted));
                ui.add_space(2.0);
                if ui.checkbox(&mut self.cfg.grayscale, if en { "Black & White / Grayscale" } else { "Hitam-Putih / Grayscale" }).changed() {
                    filter_changed = true;
                }
                if ui.checkbox(&mut self.cfg.apply_filter_to_back, if en { "Apply to Back Side" } else { "Terapkan ke Sisi Belakang" }).changed() {
                    filter_changed = true;
                }
                if ui.add(egui::Slider::new(&mut self.cfg.brightness, 60..=160).text(if en { "Brightness %" } else { "Kecerahan %" })).changed() {
                    filter_changed = true;
                }
                if ui.add(egui::Slider::new(&mut self.cfg.contrast, 60..=200).text(if en { "Contrast %" } else { "Kontras %" })).changed() {
                    filter_changed = true;
                }
                if ui.add(egui::Slider::new(&mut self.cfg.sharpness, 100..=250).text(if en { "Sharpness %" } else { "Ketajaman %" })).changed() {
                    filter_changed = true;
                }
                if filter_changed {
                    self.cfg.save();
                    self.reprocess_all_cards();
                }
            }

            ui.separator();

            if ui
                .add_sized(
                    [acc_w, 30.0],
                    egui::Button::new(
                        RichText::new(if self.sec_printer_open {
                            if en { "▼ Printer, Paper & Calibration" } else { "▼ Printer, Kertas & Kalibrasi" }
                        } else {
                            if en { "▶ Printer, Paper & Calibration" } else { "▶ Printer, Kertas & Kalibrasi" }
                        })
                        .color(Color32::WHITE)
                        .strong()
                        .size(12.0),
                    )
                    .fill(pal_acc.accent)
                    .stroke(Stroke::NONE)
                    .rounding(Rounding::same(pal_acc.rounding)),
                )
                .clicked()
            {
                self.sec_printer_open = !self.sec_printer_open;
            }
            if self.sec_printer_open {
                ui.add_space(4.0);
                egui::ComboBox::from_id_salt("cmb_printer")
                    .width(315.0)
                    .selected_text(&self.cfg.printer_name)
                    .show_ui(ui, |ui| {
                        for p in self.printers.clone() {
                            if ui.selectable_label(self.cfg.printer_name == p, &p).clicked() {
                                self.cfg.printer_name = p;
                                self.custom_devmode = None;
                                self.printer_can_duplex = printer_supports_duplex(&self.cfg.printer_name);
                                self.cfg.save();
                            }
                        }
                    });
                ui.add_space(2.0);
                if self.printer_can_duplex {
                    ui.label(RichText::new(if en { "Supports automatic Auto-Duplex" } else { "Mendukung Auto-Duplex otomatis" }).size(11.0).color(Color32::from_rgb(22, 163, 74)));
                } else {
                    ui.label(RichText::new(if en { "Non-duplex: guided Manual Duplex (flip paper)" } else { "Non-duplex: otomatis dipandu Manual Duplex (balik kertas)" }).size(11.0).color(self.palette().muted));
                }
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(if en { "Paper:" } else { "Kertas:" });
                    for (k, lbl) in [("f4", "F4 (10 Kartu)"), ("a4", "A4 (8 Kartu)")] {
                        let sel = self.cfg.paper_size.eq_ignore_ascii_case(k);
                        if ui.selectable_label(sel, lbl).clicked() {
                            self.cfg.paper_size = k.into();
                            self.custom_devmode = None;
                            self.cfg.save();
                        }
                    }
                });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let mode_lbl = match self.cfg.print_mode.as_str() {
                        "front_only" => "Depan Saja",
                        "back_only" => "Belakang Saja",
                        _ => if self.printer_can_duplex { "Auto-Duplex" } else { "Manual Duplex" },
                    };
                    egui::ComboBox::from_id_salt("cmb_print_mode")
                        .selected_text(mode_lbl)
                        .show_ui(ui, |ui| {
                            for (k, v) in [
                                ("duplex", "Bolak-Balik (Hal. 1 + 2)"),
                                ("front_only", "Depan Saja (Hal. 1)"),
                                ("back_only", "Belakang Saja (Hal. 2)"),
                            ] {
                                if ui.selectable_label(self.cfg.print_mode == k, v).clicked() {
                                    self.cfg.print_mode = k.into();
                                    self.cfg.save();
                                }
                            }
                        });
                    if ui.button(if en { "Printer Properties" } else { "Properti Printer" }).clicked() {
                        let duplex = self.cfg.print_mode == "duplex" && self.printer_can_duplex;
                        match open_printer_properties(&self.cfg.printer_name, &self.cfg.paper_size, duplex, self.custom_devmode.as_deref()) {
                            Ok(Some(dm)) => {
                                self.custom_devmode = Some(dm);
                                self.set_status("Properti printer disimpan untuk sesi cetak ini.", false);
                            }
                            Ok(None) => {}
                            Err(e) => self.set_status(format!("Gagal buka properti: {e}"), true),
                        }
                    }
                });

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label("Interval (mm):");
                    if ui.add(egui::DragValue::new(&mut self.cfg.interval_mm).speed(0.2).range(0.0..=14.0)).changed() {
                        self.cfg.save();
                    }
                    if ui.small_button("Reset 10").clicked() {
                        self.cfg.interval_mm = 10.0;
                        self.cfg.save();
                    }
                });

                ui.horizontal(|ui| {
                    ui.label(if en { "Shift Pg.2 X:" } else { "Geser Hal.2 X:" });
                    if ui.add(egui::DragValue::new(&mut self.cfg.offset_x_mm).speed(0.1).range(-10.0..=10.0)).changed() {
                        self.cfg.save();
                    }
                    ui.label("Y:");
                    if ui.add(egui::DragValue::new(&mut self.cfg.offset_y_mm).speed(0.1).range(-10.0..=10.0)).changed() {
                        self.cfg.save();
                    }
                    if ui.small_button("0").clicked() {
                        self.cfg.offset_x_mm = 0.0;
                        self.cfg.offset_y_mm = 0.0;
                        self.cfg.save();
                    }
                });

                ui.add_space(6.0);
                if ui
                    .checkbox(
                        &mut self.cfg.show_crop_marks,
                        if en { "Print Cut Guides (Crop Marks)" } else { "Cetak Garis Bantu Potong (Crop Marks)" },
                    )
                    .changed()
                {
                    self.cfg.save();
                }
                if self.cfg.show_crop_marks {
                    ui.horizontal(|ui| {
                        ui.add_space(18.0);
                        if ui
                            .checkbox(
                                &mut self.cfg.crop_marks_front_only,
                                if en { "Page 1 (Front) only" } else { "Hanya di Halaman 1 (Depan)" },
                            )
                            .changed()
                        {
                            self.cfg.save();
                        }
                    });
                }
            }
        });
    }
    fn draw_preview_panel(&mut self, ctx: &egui::Context) {
        let pal = self.palette();
        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(pal.canvas_bg))
            .show(ctx, |ui| {
                let spec = paper_spec(&self.cfg.paper_size);
                let (gap, margin_x, margin_y) = compute_sheet_metrics(self.cfg.interval_mm, &self.cfg.paper_size);

                egui::Frame::none()
                    .fill(pal.header_bg)
                    .stroke(Stroke::new(1.5_f32, pal.panel_divider))
                    .inner_margin(egui::Margin::symmetric(14.0, 6.0))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let en = self.is_en();
                            let p_tabs = if en {
                                [(PreviewTab::SideBySide, "Side by Side (Pg. 1 & 2)"), (PreviewTab::Page1Front, "Page 1 (Front)"), (PreviewTab::Page2Back, "Page 2 (Back)")]
                            } else {
                                [(PreviewTab::SideBySide, "Berdampingan (Hal. 1 & 2)"), (PreviewTab::Page1Front, "Halaman 1 (Depan)"), (PreviewTab::Page2Back, "Halaman 2 (Belakang)")]
                            };
                            for (tab, lbl) in p_tabs {
                                let active = self.preview_tab == tab;
                                let resp = ui.add(
                                    egui::Button::new(
                                        RichText::new(lbl)
                                            .size(12.0)
                                            .strong()
                                            .color(if active { pal.accent } else { pal.muted }),
                                    )
                                    .fill(if active { pal.card_bg } else { Color32::TRANSPARENT })
                                    .stroke(if active {
                                        Stroke::new(1.0_f32, pal.border)
                                    } else {
                                        Stroke::NONE
                                    })
                                    .rounding(Rounding::same(pal.rounding)),
                                );
                                if active {
                                    let r = resp.rect;
                                    ui.painter().line_segment(
                                        [Pos2::new(r.min.x + 2.0, r.max.y), Pos2::new(r.max.x - 2.0, r.max.y)],
                                        Stroke::new(2.0_f32, pal.accent),
                                    );
                                }
                                if resp.clicked() {
                                    self.preview_tab = tab;
                                }
                            }



                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.small_button("Fit").clicked() {
                                    self.cfg.preview_zoom = 62;
                                    self.cfg.save();
                                }
                                if ui.add(egui::Slider::new(&mut self.cfg.preview_zoom, 35..=120).suffix("%")).changed() {
                                    self.cfg.save();
                                }
                                ui.label(RichText::new("Zoom:").size(11.5).color(pal.muted));
                            });
                        });
                    });

                if self.cfg.package_mode == "double" {
                    let presets_clone = self.cfg.presets.clone();
                    let label_for = |sel: &Option<String>, _slot_name: &str| -> String {
                        match sel.as_deref() {
                            Some(id) => presets_clone
                                .iter()
                                .find(|p| p.id == id)
                                .map(|p| p.name.clone())
                                .unwrap_or_else(|| "Pilih Preset...".into()),
                            None => "Pilih Preset...".into(),
                        }
                    };
                    let lbl_b = label_for(&self.cfg.selected_back_b, "Kartu B");
                    let lbl_a = label_for(&self.cfg.selected_back_a, "Kartu A");

                    egui::Frame::none()
                        .fill(pal.sidebar_bg)
                        .stroke(Stroke::new(1.0_f32, pal.border))
                        .inner_margin(egui::Margin::symmetric(14.0, 5.0))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("SISI BELAKANG HAL. 2:").size(11.0).strong().color(pal.muted));
                                ui.add_space(6.0);
                                ui.label(RichText::new("Kolom Kiri (Belakang B):").size(11.5).strong().color(pal.text));
                                egui::ComboBox::from_id_salt("cmb_back_col_left_b")
                                    .width(175.0)
                                    .selected_text(&lbl_b)
                                    .show_ui(ui, |ui| {
                                        for p in &presets_clone {
                                            if ui.selectable_label(self.cfg.selected_back_b.as_deref() == Some(p.id.as_str()), &p.name).clicked() {
                                                self.cfg.selected_back_b = Some(p.id.clone());
                                                self.active_back_tab = FrontSlot::B;
                                                self.cfg.save();
                                            }
                                        }
                                    });
                                ui.add_space(14.0);
                                ui.label(RichText::new("Kolom Kanan (Belakang A):").size(11.5).strong().color(pal.text));
                                egui::ComboBox::from_id_salt("cmb_back_col_right_a")
                                    .width(175.0)
                                    .selected_text(&lbl_a)
                                    .show_ui(ui, |ui| {
                                        for p in &presets_clone {
                                            if ui.selectable_label(self.cfg.selected_back_a.as_deref() == Some(p.id.as_str()), &p.name).clicked() {
                                                self.cfg.selected_back_a = Some(p.id.clone());
                                                self.active_back_tab = FrontSlot::A;
                                                self.cfg.save();
                                            }
                                        }
                                    });
                            });
                        });
                }

                let (page1, page2) = self.build_pages_textures();
                let mm_to_px = 2.6 * (self.cfg.preview_zoom as f32 / 100.0);
                let sheet_w = spec.w_mm * mm_to_px;
                let sheet_h = spec.h_mm * mm_to_px;
                let card_w = (CARD_W_MM * mm_to_px).max(8.0);
                let card_h = (CARD_H_MM * mm_to_px).max(8.0);
                let pad = 24.0f32;
                let gap_sheets = 28.0f32;
                let header_h = 22.0f32;
                let off_x = self.cfg.offset_x_mm;
                let off_y = self.cfg.offset_y_mm;

                let en_p = self.is_en();
                let lbl_p1 = if en_p { "PAGE 1 — FRONT SIDE".to_string() } else { "HALAMAN 1 — SISI DEPAN".to_string() };
                let lbl_p2 = if off_x.abs() > 0.05 || off_y.abs() > 0.05 {
                    if en_p {
                        format!("PAGE 2 — BACK SIDE (Shift X:{off_x:+.1}, Y:{off_y:+.1} mm)")
                    } else {
                        format!("HALAMAN 2 — SISI BELAKANG (Geser X:{off_x:+.1}, Y:{off_y:+.1} mm)")
                    }
                } else if en_p {
                    "PAGE 2 — BACK SIDE".to_string()
                } else {
                    "HALAMAN 2 — SISI BELAKANG".to_string()
                };
                let sheets: Vec<(String, &Vec<Option<&TextureHandle>>, f32, f32, bool)> = match self.preview_tab {
                    PreviewTab::SideBySide => vec![
                        (lbl_p1, &page1, 0.0, 0.0, true),
                        (lbl_p2, &page2, off_x, off_y, false),
                    ],
                    PreviewTab::Page1Front => vec![(lbl_p1, &page1, 0.0, 0.0, true)],
                    PreviewTab::Page2Back => vec![(lbl_p2, &page2, off_x, off_y, false)],
                };

                let total_w = pad * 2.0
                    + sheet_w * (sheets.len() as f32)
                    + gap_sheets * (sheets.len().saturating_sub(1) as f32);
                let total_h = pad * 2.0 + header_h + sheet_h;

                egui::ScrollArea::both().auto_shrink([false; 2]).show(ui, |ui| {
                    let avail_w = ui.available_width();
                    let canvas_w = total_w.max(avail_w);
                    let start_x = ((canvas_w - total_w) * 0.5).max(0.0) + pad;

                    let avail_h = ui.available_height();
                    let (rect, _) = ui.allocate_exact_size(Vec2::new(canvas_w, total_h.max(avail_h)), egui::Sense::hover());
                    self.paint_bg_pattern(ui.painter(), rect);
                    let painter = ui.painter_at(rect);

                    let sheet_lbl_col = match self.cfg.ui_theme.as_str() {
                        "dark" => Color32::from_rgb(241, 245, 249),
                        "classic" => Color32::from_rgb(77, 54, 34),
                        _ => Color32::from_rgb(51, 65, 85),
                    };

                    for (i, (label, cards, ox_mm, oy_mm, is_front_sheet)) in sheets.iter().enumerate() {
                        let sx = rect.min.x + start_x + (i as f32) * (sheet_w + gap_sheets);
                        let sy = rect.min.y + pad + header_h;

                        painter.text(
                            Pos2::new(sx, rect.min.y + pad + 4.0),
                            egui::Align2::LEFT_TOP,
                            label,
                            egui::FontId::proportional(12.0),
                            sheet_lbl_col,
                        );

                        let shadow_rect = Rect::from_min_size(Pos2::new(sx + 4.0, sy + 4.0), Vec2::new(sheet_w, sheet_h));
                        painter.rect_filled(shadow_rect, 1.0, pal.paper_shadow);

                        let paper_rect = Rect::from_min_size(Pos2::new(sx, sy), Vec2::new(sheet_w, sheet_h));
                        painter.rect_filled(paper_rect, 0.0, Color32::WHITE);
                        painter.rect_stroke(paper_rect, 0.0, Stroke::new(1.0_f32, Color32::from_rgb(148, 163, 184)));

                        for r in 0..spec.rows {
                            for c in 0..spec.cols {
                                let idx = r * spec.cols + c;
                                let cx = sx + (margin_x + (c as f32) * (CARD_W_MM + gap) + *ox_mm) * mm_to_px;
                                let cy = sy + (margin_y + (r as f32) * (CARD_H_MM + gap) + *oy_mm) * mm_to_px;
                                let card_rect = Rect::from_min_size(Pos2::new(cx, cy), Vec2::new(card_w, card_h));

                                if let Some(Some(tex)) = cards.get(idx) {
                                    painter.image(
                                        tex.id(),
                                        card_rect,
                                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                        Color32::WHITE,
                                    );
                                    if self.cfg.show_crop_marks && (*is_front_sheet || !self.cfg.crop_marks_front_only) {
                                        let off_mm = if gap < 1.5 { 0.2 } else { (gap * 0.15).clamp(0.4, 0.8) };
                                        let len_mm = if gap < 1.5 { 1.5 } else { (gap * 0.32).clamp(1.2, 3.0) };
                                        let o = (off_mm * mm_to_px).max(1.0);
                                        let l = (len_mm * mm_to_px).max(3.0);
                                        let st = Stroke::new(1.0_f32, Color32::from_rgb(90, 90, 90));
                                        let (x0, y0, x1, y1) = (card_rect.min.x, card_rect.min.y, card_rect.max.x, card_rect.max.y);
                                        // 4 corner ticks
                                        painter.line_segment([Pos2::new(x0 - o - l, y0), Pos2::new(x0 - o, y0)], st);
                                        painter.line_segment([Pos2::new(x0, y0 - o - l), Pos2::new(x0, y0 - o)], st);
                                        painter.line_segment([Pos2::new(x1 + o, y0), Pos2::new(x1 + o + l, y0)], st);
                                        painter.line_segment([Pos2::new(x1, y0 - o - l), Pos2::new(x1, y0 - o)], st);
                                        painter.line_segment([Pos2::new(x0 - o - l, y1), Pos2::new(x0 - o, y1)], st);
                                        painter.line_segment([Pos2::new(x0, y1 + o), Pos2::new(x0, y1 + o + l)], st);
                                        painter.line_segment([Pos2::new(x1 + o, y1), Pos2::new(x1 + o + l, y1)], st);
                                        painter.line_segment([Pos2::new(x1, y1 + o), Pos2::new(x1, y1 + o + l)], st);
                                    }
                                } else {
                                    painter.rect_filled(card_rect, 1.0, Color32::from_rgb(248, 250, 252));
                                    painter.rect_stroke(card_rect, 1.0, Stroke::new(1.0_f32, Color32::from_rgb(203, 213, 225)));
                                }
                            }
                        }
                    }
                });
            });
    }
    fn draw_crop_modal(&mut self, ctx: &egui::Context) {
        let mut applied: Option<(CropTarget, RgbImage)> = None;
        let mut closed = false;

        if let Some(modal) = &mut self.crop_modal {
            modal.ensure_rotated();
            if modal.tex_dirty {
                let ci = rgb_to_egui_color_image(&modal.rot_img);
                modal.rot_tex = Some(ctx.load_texture("crop_modal_tex", ci, TextureOptions::LINEAR));
                modal.tex_dirty = false;
            }

            let mut open = true;
            egui::Window::new(&modal.title)
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    let canvas_size = Vec2::new(CROP_CANVAS_W, CROP_CANVAS_H);
                    let (rect, resp) = ui.allocate_exact_size(canvas_size, egui::Sense::click_and_drag());

                    if resp.hovered() {
                        if let Some(pos) = resp.hover_pos() {
                            let local = Pos2::new(pos.x - rect.min.x, pos.y - rect.min.y);
                            let hm = if modal.drag_mode != CropDragMode::None { modal.drag_mode } else { modal.hit_test_mode(local) };
                            let icon = match hm {
                                CropDragMode::ResizeNW | CropDragMode::ResizeSE => egui::CursorIcon::ResizeNwSe,
                                CropDragMode::ResizeNE | CropDragMode::ResizeSW => egui::CursorIcon::ResizeNeSw,
                                CropDragMode::ResizeN | CropDragMode::ResizeS => egui::CursorIcon::ResizeVertical,
                                CropDragMode::ResizeW | CropDragMode::ResizeE => egui::CursorIcon::ResizeHorizontal,
                                CropDragMode::MoveBox => egui::CursorIcon::Move,
                                _ => egui::CursorIcon::Grab,
                            };
                            ui.ctx().set_cursor_icon(icon);
                        }
                        let scroll = ui.input(|i| i.raw_scroll_delta.y);
                        if scroll.abs() > 0.1 {
                            let factor = if scroll > 0.0 { 1.08 } else { 1.0 / 1.08 };
                            modal.zoom = (modal.zoom * factor).clamp(0.3, 6.0);
                        }
                    }

                    if resp.drag_started() {
                        modal.drag_mode = resp.interact_pointer_pos()
                            .map(|pos| modal.hit_test_mode(Pos2::new(pos.x - rect.min.x, pos.y - rect.min.y)))
                            .unwrap_or(CropDragMode::MoveImage);
                    }

                    if resp.dragged() {
                        let d = resp.drag_delta();
                        let (min_w, min_h, pad) = (48.0_f32, 32.0_f32, 4.0_f32);
                        let (mx, my) = (CROP_CANVAS_W - pad, CROP_CANVAS_H - pad);
                        match modal.drag_mode {
                            CropDragMode::MoveImage | CropDragMode::None => modal.pan += d,
                            CropDragMode::MoveBox => {
                                let (w, h) = (modal.crop_box.width(), modal.crop_box.height());
                                let nx = (modal.crop_box.min.x + d.x).clamp(pad, (mx - w).max(pad));
                                let ny = (modal.crop_box.min.y + d.y).clamp(pad, (my - h).max(pad));
                                modal.crop_box = Rect::from_min_size(Pos2::new(nx, ny), Vec2::new(w, h));
                            }
                            CropDragMode::ResizeNW => {
                                modal.crop_box.min.x = (modal.crop_box.min.x + d.x).clamp(pad, modal.crop_box.max.x - min_w);
                                modal.crop_box.min.y = (modal.crop_box.min.y + d.y).clamp(pad, modal.crop_box.max.y - min_h);
                            }
                            CropDragMode::ResizeNE => {
                                modal.crop_box.max.x = (modal.crop_box.max.x + d.x).clamp(modal.crop_box.min.x + min_w, mx);
                                modal.crop_box.min.y = (modal.crop_box.min.y + d.y).clamp(pad, modal.crop_box.max.y - min_h);
                            }
                            CropDragMode::ResizeSW => {
                                modal.crop_box.min.x = (modal.crop_box.min.x + d.x).clamp(pad, modal.crop_box.max.x - min_w);
                                modal.crop_box.max.y = (modal.crop_box.max.y + d.y).clamp(modal.crop_box.min.y + min_h, my);
                            }
                            CropDragMode::ResizeSE => {
                                modal.crop_box.max.x = (modal.crop_box.max.x + d.x).clamp(modal.crop_box.min.x + min_w, mx);
                                modal.crop_box.max.y = (modal.crop_box.max.y + d.y).clamp(modal.crop_box.min.y + min_h, my);
                            }
                            CropDragMode::ResizeN => modal.crop_box.min.y = (modal.crop_box.min.y + d.y).clamp(pad, modal.crop_box.max.y - min_h),
                            CropDragMode::ResizeS => modal.crop_box.max.y = (modal.crop_box.max.y + d.y).clamp(modal.crop_box.min.y + min_h, my),
                            CropDragMode::ResizeW => modal.crop_box.min.x = (modal.crop_box.min.x + d.x).clamp(pad, modal.crop_box.max.x - min_w),
                            CropDragMode::ResizeE => modal.crop_box.max.x = (modal.crop_box.max.x + d.x).clamp(modal.crop_box.min.x + min_w, mx),
                        }
                    } else {
                        modal.drag_mode = CropDragMode::None;
                    }

                    let painter = ui.painter_at(rect);
                    painter.rect_filled(rect, 4.0, Color32::from_rgb(15, 23, 42));

                    let eff_scale = modal.base_scale * modal.zoom;
                    let half_w = modal.rot_img.width() as f32 * eff_scale * 0.5;
                    let half_h = modal.rot_img.height() as f32 * eff_scale * 0.5;
                    let img_center = rect.center() + modal.pan;
                    if let Some(tex) = &modal.rot_tex {
                        if modal.fine_rot.abs() <= 0.005 {
                            let img_rect = Rect::from_center_size(img_center, Vec2::new(half_w * 2.0, half_h * 2.0));
                            painter.image(tex.id(), img_rect, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
                        } else {
                            let rad = modal.fine_rot.to_radians();
                            let (cos_a, sin_a) = (rad.cos(), rad.sin());
                            let rot_pt = |vx: f32, vy: f32| -> Pos2 {
                                Pos2::new(
                                    img_center.x + vx * cos_a + vy * sin_a,
                                    img_center.y - vx * sin_a + vy * cos_a,
                                )
                            };
                            let mut mesh = egui::Mesh::with_texture(tex.id());
                            mesh.vertices.push(egui::epaint::Vertex { pos: rot_pt(-half_w, -half_h), uv: Pos2::new(0.0, 0.0), color: Color32::WHITE });
                            mesh.vertices.push(egui::epaint::Vertex { pos: rot_pt( half_w, -half_h), uv: Pos2::new(1.0, 0.0), color: Color32::WHITE });
                            mesh.vertices.push(egui::epaint::Vertex { pos: rot_pt( half_w,  half_h), uv: Pos2::new(1.0, 1.0), color: Color32::WHITE });
                            mesh.vertices.push(egui::epaint::Vertex { pos: rot_pt(-half_w,  half_h), uv: Pos2::new(0.0, 1.0), color: Color32::WHITE });
                            mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
                            painter.add(egui::Shape::mesh(mesh));
                        }
                    }

                    let crop_rect = Rect::from_min_max(
                        Pos2::new(rect.min.x + modal.crop_box.min.x, rect.min.y + modal.crop_box.min.y),
                        Pos2::new(rect.min.x + modal.crop_box.max.x, rect.min.y + modal.crop_box.max.y),
                    );
                    let (bw, bh) = (crop_rect.width(), crop_rect.height());
                    let shade = Color32::from_rgba_unmultiplied(15, 23, 42, 165);
                    painter.rect_filled(Rect::from_min_max(rect.min, Pos2::new(rect.max.x, crop_rect.min.y)), 0.0, shade);
                    painter.rect_filled(Rect::from_min_max(Pos2::new(rect.min.x, crop_rect.max.y), rect.max), 0.0, shade);
                    painter.rect_filled(Rect::from_min_max(Pos2::new(rect.min.x, crop_rect.min.y), Pos2::new(crop_rect.min.x, crop_rect.max.y)), 0.0, shade);
                    painter.rect_filled(Rect::from_min_max(Pos2::new(crop_rect.max.x, crop_rect.min.y), Pos2::new(rect.max.x, crop_rect.max.y)), 0.0, shade);
                    painter.rect_stroke(crop_rect, 0.0, Stroke::new(2.0_f32, Color32::from_rgb(56, 189, 248)));

                    let guide = Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 90));
                    for k in 1..3 {
                        let f = k as f32 / 3.0;
                        let gx = crop_rect.min.x + bw * f;
                        let gy = crop_rect.min.y + bh * f;
                        painter.line_segment([Pos2::new(gx, crop_rect.min.y), Pos2::new(gx, crop_rect.max.y)], guide);
                        painter.line_segment([Pos2::new(crop_rect.min.x, gy), Pos2::new(crop_rect.max.x, gy)], guide);
                    }

                    let (cx, cy) = (crop_rect.center().x, crop_rect.center().y);
                    for hpos in [
                        crop_rect.left_top(), crop_rect.right_top(), crop_rect.left_bottom(), crop_rect.right_bottom(),
                        Pos2::new(cx, crop_rect.min.y), Pos2::new(cx, crop_rect.max.y), Pos2::new(crop_rect.min.x, cy), Pos2::new(crop_rect.max.x, cy),
                    ] {
                        let hr = Rect::from_center_size(hpos, Vec2::splat(9.0));
                        painter.rect_filled(hr, 1.5, Color32::WHITE);
                        painter.rect_stroke(hr, 1.5, Stroke::new(1.5_f32, Color32::from_rgb(14, 165, 233)));
                    }

                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("↺ -90°").clicked() { modal.rot_steps_90 = (modal.rot_steps_90 + 90) % 360; }
                        if ui.button("↻ +90°").clicked() { modal.rot_steps_90 = (modal.rot_steps_90 + 270) % 360; }
                        ui.separator();
                        ui.label("Luruskan:");
                        if ui.small_button("−").on_hover_text("-0.1°").clicked() {
                            modal.fine_rot = ((modal.fine_rot - 0.1) * 10.0).round() / 10.0;
                            modal.fine_rot = modal.fine_rot.clamp(-15.0, 15.0);
                        }
                        {
                            let old_w = ui.spacing().slider_width;
                            ui.spacing_mut().slider_width = 190.0;
                            ui.add(
                                egui::Slider::new(&mut modal.fine_rot, -5.0..=5.0)
                                    .clamping(egui::SliderClamping::Never)
                                    .step_by(0.1)
                                    .drag_value_speed(0.02)
                                    .fixed_decimals(1)
                                    .suffix("°"),
                            );
                            ui.spacing_mut().slider_width = old_w;
                        }
                        if ui.small_button("+").on_hover_text("+0.1°").clicked() {
                            modal.fine_rot = ((modal.fine_rot + 0.1) * 10.0).round() / 10.0;
                            modal.fine_rot = modal.fine_rot.clamp(-15.0, 15.0);
                        }
                        if ui.small_button("0°").clicked() { modal.fine_rot = 0.0; }
                        ui.separator();
                        ui.label("Zoom:");
                        ui.add(egui::Slider::new(&mut modal.zoom, 0.3..=5.0));
                        if ui.small_button("Auto Pas").on_hover_text("Deteksi tepi & luruskan kartu otomatis").clicked() {
                            modal.run_auto_detect();
                        }
                        if ui.small_button("Reset").clicked() {
                            modal.zoom = 1.0;
                            modal.pan = Vec2::ZERO;
                            modal.fine_rot = 0.0;
                            modal.crop_box = CropModal::default_crop_box();
                            modal.auto_note = None;
                        }
                    });

                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        let hint_txt = if let Some(note) = &modal.auto_note {
                            format!("{note} • Tarik sudut/tepi biru jika perlu, Enter Terapkan.")
                        } else {
                            "Tarik sudut/tepi biru untuk crop manual, geser kotak biru/gambar, scroll zoom, Enter Terapkan.".into()
                        };
                        ui.label(
                            RichText::new(hint_txt)
                                .size(11.0)
                                .color(Color32::from_rgb(100, 116, 139)),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
                            if ui
                                .add(
                                    egui::Button::new(RichText::new("Terapkan (Enter)").color(Color32::WHITE).strong())
                                        .fill(Color32::from_rgb(37, 99, 235)),
                                )
                                .clicked()
                                || enter
                            {
                                let out = modal.apply_crop();
                                applied = Some((modal.target, out));
                            }
                            if ui.button("Batal").clicked() {
                                closed = true;
                            }
                        });
                    });
                });
            if !open {
                closed = true;
            }
        }

        if let Some((target, cropped)) = applied {
            self.crop_modal = None;
            match target {
                CropTarget::Front(slot) => {
                    let filtered = apply_card_filter(&cropped, &self.cfg, false);
                    let st = self.slot_mut(slot);
                    st.cropped = Some(cropped);
                    st.filtered = Some(filtered);
                    self.textures_need_sync = true;
                    self.set_status("Potongan kartu diterapkan — siap cetak (Ctrl+P)!", false);
                }
                CropTarget::DualFront => {}
                CropTarget::NewPreset => {
                    if let Some(pm) = &mut self.add_preset_modal {
                        pm.cropped = Some(cropped);
                        pm.tex_dirty = true;
                    }
                }
            }
        } else if closed {
            self.crop_modal = None;
        }
    }

    fn draw_add_preset_modal(&mut self, ctx: &egui::Context) {
        let mut do_save: Option<(String, RgbImage)> = None;
        let mut do_scan = false;
        let mut do_pick = false;
        let mut do_edit = false;
        let mut close_modal = false;

        if let Some(pm) = &mut self.add_preset_modal {
            if pm.tex_dirty {
                if let Some(img) = &pm.cropped {
                    let ci = rgb_to_egui_color_image(img);
                    pm.tex = Some(ctx.load_texture("add_preset_preview", ci, TextureOptions::LINEAR));
                }
                pm.tex_dirty = false;
            }

            let mut open = true;
            egui::Window::new("Tambah Preset Sisi Belakang Permanen")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Nama Preset:");
                        ui.add(egui::TextEdit::singleline(&mut pm.name).desired_width(240.0));
                    });
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.add_enabled(!self.is_scanning, egui::Button::new("Scan dari Scanner")).clicked() {
                            do_scan = true;
                        }
                        if ui.button("Pilih File Gambar...").clicked() {
                            do_pick = true;
                        }
                        if pm.cropped.is_some() && ui.button("Edit / Crop").clicked() {
                            do_edit = true;
                        }
                    });
                    ui.add_space(8.0);
                    let (r, _) = ui.allocate_exact_size(Vec2::new(340.0, 214.0), egui::Sense::hover());
                    if let Some(tex) = &pm.tex {
                        ui.painter().image(tex.id(), r, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
                    } else {
                        ui.painter().rect_filled(r, 4.0, Color32::from_rgb(248, 250, 252));
                        ui.painter().rect_stroke(r, 4.0, Stroke::new(1.0_f32, Color32::from_rgb(203, 213, 225)));
                        ui.painter().text(
                            r.center(),
                            egui::Align2::CENTER_CENTER,
                            "Scan atau Pilih Gambar Sisi Belakang",
                            egui::FontId::proportional(12.0),
                            Color32::from_rgb(100, 116, 139),
                        );
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let can_save = pm.cropped.is_some() && !pm.name.trim().is_empty();
                            if ui
                                .add_enabled(
                                    can_save,
                                    egui::Button::new(RichText::new("Simpan Preset").color(Color32::WHITE).strong())
                                        .fill(Color32::from_rgb(22, 163, 74)),
                                )
                                .clicked()
                            {
                                if let Some(img) = pm.cropped.clone() {
                                    do_save = Some((pm.name.trim().to_string(), img));
                                }
                            }
                            if ui.button("Batal").clicked() {
                                close_modal = true;
                            }
                        });
                    });
                });
            if !open {
                close_modal = true;
            }
        }

        if do_scan {
            self.trigger_scan(ctx.clone(), Some(CropTarget::NewPreset));
        }
        if do_pick {
            if let Some(path) = rfd::FileDialog::new()
                .set_title("Pilih Gambar Sisi Belakang")
                .add_filter("Gambar", &["jpg", "jpeg", "png", "bmp", "webp"])
                .pick_file()
            {
                if let Ok(img) = image::open(&path) {
                    let rgb = img.to_rgb8();
                    let fitted = extract_crop_white_bg(&rgb, 0.0, 0.0, rgb.width() as f32, rgb.height() as f32, OUT_W, OUT_H);
                    if let Some(pm) = &mut self.add_preset_modal {
                        pm.raw_src = Some(rgb);
                        pm.cropped = Some(fitted);
                        pm.tex_dirty = true;
                    }
                }
            }
        }
        if do_edit {
            if let Some(pm) = &self.add_preset_modal {
                if let Some(src) = pm.raw_src.clone().or_else(|| pm.cropped.clone()) {
                    self.crop_modal = Some(CropModal::new(
                        CropTarget::NewPreset,
                        "Potong Preset Sisi Belakang (8,6 × 5,6 cm)".into(),
                        src,
                        None,
                    ));
                }
            }
        }
        if let Some((name, img)) = do_save {
            self.add_preset_modal = None;
            self.save_new_preset(name, img);
        } else if close_modal {
            self.add_preset_modal = None;
        }
    }

    fn draw_manual_duplex_modal(&mut self, ctx: &egui::Context) {
        if self.manual_duplex_modal.is_none() {
            return;
        }
        let pal = self.palette();
        let mut do_continue = false;
        let mut do_cancel = false;
        let printer_lbl = self
            .manual_duplex_modal
            .as_ref()
            .map(|j| j.printer_name.clone())
            .unwrap_or_default();

        let en = self.is_en();
        egui::Window::new(if en { "Manual Duplex — Flip Paper" } else { "Manual Duplex — Balik Kertas" })
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .fixed_size([410.0, 165.0])
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(if en {
                        format!("Page 1 (Front Side) has been sent to {printer_lbl}.")
                    } else {
                        format!("Halaman 1 (Sisi Depan) sudah dikirim ke {printer_lbl}.")
                    })
                    .strong(),
                );
                ui.add_space(6.0);
                ui.label(if en {
                    "Wait for the sheet to finish printing, flip and reload it into the tray, then click below to print Page 2 (Back Side)."
                } else {
                    "Tunggu kertas selesai keluar, balik kertas lalu masukkan kembali ke tray printer, kemudian klik tombol di bawah untuk mencetak Halaman 2 (Sisi Belakang)."
                });
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(if en { "Continue Printing Pg. 2 (Back)" } else { "Lanjut Cetak Hal. 2 (Belakang)" })
                                    .color(Color32::WHITE)
                                    .strong(),
                            )
                            .fill(pal.cta_bg)
                            .min_size(Vec2::new(225.0, 32.0)),
                        )
                        .clicked()
                    {
                        do_continue = true;
                    }
                    if ui
                        .add(egui::Button::new(if en { "Cancel" } else { "Batal" }).min_size(Vec2::new(80.0, 32.0)))
                        .clicked()
                    {
                        do_cancel = true;
                    }
                });
            });

        if do_continue {
            if let Some(job) = self.manual_duplex_modal.take() {
                self.trigger_manual_duplex_page2(ctx.clone(), job);
            }
        } else if do_cancel {
            self.manual_duplex_modal = None;
            self.set_status("Cetak Halaman 2 dibatalkan.", false);
        }
    }

    fn draw_guide_modal(&mut self, ctx: &egui::Context) {
        if !self.guide_open {
            return;
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Escape) || i.key_pressed(egui::Key::Enter)) {
            self.guide_open = false;
            return;
        }
        let en = self.is_en();
        if !en && self.guide_scan_tex.is_none() {
            if let Ok(dyn_img) = image::load_from_memory(include_bytes!("../assets/scan_guide_ref.png")) {
                let rgba = dyn_img.to_rgba8();
                let size = [rgba.width() as usize, rgba.height() as usize];
                let ci = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
                self.guide_scan_tex = Some(ctx.load_texture("guide_scan_ref", ci, TextureOptions::LINEAR));
            }
        }
        if en && self.guide_scan_tex_en.is_none() {
            if let Ok(dyn_img) = image::load_from_memory(include_bytes!("../assets/scan_guide_ref_en.png")) {
                let rgba = dyn_img.to_rgba8();
                let size = [rgba.width() as usize, rgba.height() as usize];
                let ci = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
                self.guide_scan_tex_en = Some(ctx.load_texture("guide_scan_ref_en", ci, TextureOptions::LINEAR));
            }
        }
        let pal = self.palette();

        egui::Area::new(egui::Id::new("guide_modal_backdrop"))
            .order(egui::Order::Middle)
            .fixed_pos(Pos2::ZERO)
            .interactable(true)
            .show(ctx, |ui| {
                let screen = ctx.screen_rect();
                ui.allocate_rect(screen, egui::Sense::click());
                ui.painter().rect_filled(screen, Rounding::ZERO, Color32::from_black_alpha(115));
            });

        let mut close_now = false;
        let steps: [(&str, &str, &str); 4] = if en {
            [
                ("1", "Choose Mode & Paper Size", "Pick 1 Card or 2 Cards mode on the left panel, then set paper size F4 (10 cards) or A4 (8 cards) in Settings."),
                ("2", "Place Card at Corner Guide & Scan (F2)", "Place card face-down flush against the white corner arrow mark on your scanner glass (see reference image below), then press F2. You can also use Choose File or Drag & Drop."),
                ("3", "Pick Back Side Preset", "Select a back-side preset on the left panel, or click + Add Preset to save a new back-side template permanently."),
                ("4", "Select Printer & Print (Ctrl+P)", "Pick your physical printer above the Print button and press Ctrl+P. Non-duplex printers are automatically guided via Manual Duplex."),
            ]
        } else {
            [
                ("1", "Pilih Mode & Ukuran Kertas", "Pilih mode 1 Kartu atau 2 Kartu di panel kiri, lalu atur ukuran kertas F4 (10 kartu) atau A4 (8 kartu) di menu Pengaturan."),
                ("2", "Taruh Kartu di Sudut Panduan & Scan (F2)", "Tengkurapkan kartu (sisi depan menghadap kaca) rapat ke sudut tanda panah/siku putih pada kaca scanner (lihat gambar referensi di bawah), lalu tekan F2. Bisa juga lewat Pilih File atau Drag & Drop."),
                ("3", "Pilih Preset Sisi Belakang", "Pilih preset sisi belakang di panel kiri, atau klik + Tambah untuk menyimpan gambar belakang baru secara permanen."),
                ("4", "Pilih Printer & Cetak (Ctrl+P)", "Pilih printer fisik di atas tombol Cetak lalu tekan Ctrl+P. Printer tanpa duplex otomatis dipandu lewat jendela Manual Duplex untuk membalik kertas."),
            ]
        };

        let max_scroll_h = (ctx.screen_rect().height() - 185.0).clamp(300.0, 560.0);
        let win_title = if en {
            format!("Quick Guide — Tools Copy ID Card Universal ({APP_VERSION})")
        } else {
            format!("Panduan Cepat — Tools Copy ID Card Universal ({APP_VERSION})")
        };

        egui::Window::new(win_title)
            .order(egui::Order::Foreground)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .min_width(700.0)
            .max_width(700.0)
            .frame(
                egui::Frame::window(&ctx.style())
                    .fill(pal.card_bg)
                    .stroke(Stroke::new(1.5_f32, pal.accent_border))
                    .rounding(Rounding::same(pal.rounding + 4.0))
                    .inner_margin(egui::Margin::same(16.0)),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .max_height(max_scroll_h)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(if en { "Follow these 4 quick steps to scan & print ID cards:" } else { "Ikuti 4 langkah singkat berikut untuk mulai scan & cetak kartu ID:" }).color(pal.muted).size(12.0));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.label(RichText::new(format!("{}  •  {} {}", APP_VERSION, if en { "By" } else { "Oleh" }, APP_AUTHOR)).color(pal.accent).size(11.0).strong());
                            });
                        });
                        ui.add_space(8.0);

                        for (num, title, desc) in steps {
                            egui::Frame::none()
                                .fill(pal.sidebar_bg)
                                .stroke(Stroke::new(1.0_f32, pal.border))
                                .rounding(Rounding::same(pal.rounding))
                                .inner_margin(egui::Margin::symmetric(10.0, 7.0))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal_top(|ui| {
                                        let (badge_rect, _) = ui.allocate_exact_size(Vec2::new(24.0, 24.0), egui::Sense::hover());
                                        ui.painter().rect_filled(badge_rect, Rounding::same(6.0), pal.accent);
                                        ui.painter().text(badge_rect.center(), egui::Align2::CENTER_CENTER, num, egui::FontId::proportional(13.0), Color32::WHITE);
                                        ui.add_space(8.0);
                                        ui.vertical(|ui| {
                                            ui.label(RichText::new(title).color(pal.text).size(12.5).strong());
                                            ui.add_space(2.0);
                                            ui.label(RichText::new(desc).color(pal.muted).size(11.5));
                                        });
                                    });
                                });
                            ui.add_space(5.0);
                        }

                        ui.add_space(4.0);
                        egui::Frame::none()
                            .fill(pal.sidebar_bg)
                            .stroke(Stroke::new(1.2_f32, pal.accent_border))
                            .rounding(Rounding::same(pal.rounding))
                            .inner_margin(egui::Margin::same(10.0))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(RichText::new(if en { "Scanner Glass Card Placement Reference (Direct Scan F2)" } else { "Referensi Posisi Menaruh Kartu di Kaca Scanner (Scan Langsung F2)" }).color(pal.text).size(12.5).strong());
                                ui.add_space(3.0);
                                ui.label(RichText::new(if en {
                                    "Every printer brand & model places the white corner arrow mark differently (top-left, top-right, bottom-left, or bottom-right). Always align your card to the white corner mark on your machine:"
                                } else {
                                    "Setiap merek & tipe printer memiliki letak garis/panah siku putih yang berbeda (bisa di pojok kiri atas, kanan atas, kiri bawah, atau kanan bawah). Selalu jadikan sudut tanda putih di kaca mesin Anda sebagai patokan:"
                                }).color(pal.muted).size(11.3));
                                ui.add_space(7.0);

                                let tex_opt = if en { self.guide_scan_tex_en.as_ref().or(self.guide_scan_tex.as_ref()) } else { self.guide_scan_tex.as_ref() };
                                if let Some(tex) = tex_opt {
                                    let avail_w = ui.available_width().max(200.0);
                                    let tex_sz = tex.size_vec2();
                                    let aspect = if tex_sz.x > 0.0 { tex_sz.y / tex_sz.x } else { 0.375 };
                                    ui.add(egui::Image::new(tex).fit_to_exact_size(Vec2::new(avail_w, avail_w * aspect)).rounding(Rounding::same(6.0)));
                                    ui.add_space(7.0);
                                }

                                ui.label(RichText::new(if en { "• Place the card face-down (front facing glass) and align its edges flush to the white corner arrow mark." } else { "• Tengkurapkan kartu (sisi depan menghadap kaca) dan rapatkan tepinya pas ke sudut tanda siku/panah putih." }).color(pal.text).size(11.3));
                                ui.label(RichText::new(if en { "• 2-Card Mode (A & B): place Card A at the white corner mark, then place Card B side-by-side with a ~5–10 mm gap." } else { "• Mode 2 Kartu (A & B): taruh Kartu A di sudut tanda putih, lalu sejajarkan Kartu B di sampingnya dengan celah ±5–10 mm." }).color(pal.text).size(11.3));
                                ui.label(RichText::new(if en { "• If the scan looks shifted or clipped, adjust Corner X/Y (mm) or Orientation in Settings -> Scanner Settings." } else { "• Jika hasil scan sedikit bergeser/terpotong, atur Pojok X/Y (mm) atau Orientasi di menu Pengaturan -> Pengaturan Scanner." }).color(pal.muted).size(11.2));
                            });

                        ui.add_space(8.0);
                        egui::Frame::none()
                            .fill(pal.accent_soft)
                            .stroke(Stroke::new(1.0_f32, pal.accent_border))
                            .rounding(Rounding::same(pal.rounding))
                            .inner_margin(egui::Margin::symmetric(10.0, 7.0))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(RichText::new(if en { "Shortcuts:  F2 Scan  •  Drag & Drop Image  •  Ctrl+P Print  •  Click Card = Edit / Crop" } else { "Pintasan:  F2 Scan  •  Drag & Drop Gambar  •  Ctrl+P Cetak  •  Klik Kartu = Edit / Crop" }).color(pal.accent).size(11.5).strong());
                            });
                    });

                ui.add_space(10.0);
                ui.separator();
                ui.add_space(8.0);

                ui.horizontal(|ui| {
                    let mut hide_on_startup = !self.cfg.show_guide_on_startup;
                    if ui.checkbox(&mut hide_on_startup, RichText::new(if en { "Don't show again on startup" } else { "Jangan tampilkan lagi saat buka aplikasi" }).color(pal.text).size(12.0)).changed() {
                        self.cfg.show_guide_on_startup = !hide_on_startup;
                        self.cfg.save();
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.add(egui::Button::new(RichText::new(if en { "Get Started" } else { "Mulai Pakai" }).color(Color32::WHITE).size(12.5).strong()).fill(pal.cta_bg).rounding(Rounding::same(pal.rounding)).min_size(Vec2::new(124.0, 32.0))).clicked() {
                            close_now = true;
                        }
                    });
                });
            });

        if close_now {
            self.guide_open = false;
        }
    }

    fn draw_delete_confirm(&mut self, ctx: &egui::Context) {
        let Some(del_id) = self.confirm_delete_preset.clone() else {
            return;
        };
        let mut do_del = false;
        let mut cancel = false;
        let en = self.is_en();
        egui::Window::new(if en { "Delete Back Side Preset?" } else { "Hapus Preset Sisi Belakang?" })
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.label(if en { "This back-side preset will be permanently deleted from the local folder." } else { "Preset sisi belakang ini akan dihapus permanen dari folder lokal." });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui
                        .add(egui::Button::new(RichText::new(if en { "Yes, Delete" } else { "Ya, Hapus" }).color(Color32::WHITE)).fill(Color32::from_rgb(220, 38, 38)))
                        .clicked()
                    {
                        do_del = true;
                    }
                    if ui.button(if en { "Cancel" } else { "Batal" }).clicked() {
                        cancel = true;
                    }
                });
            });
        if do_del {
            self.confirm_delete_preset = None;
            self.delete_preset(&del_id);
        } else if cancel {
            self.confirm_delete_preset = None;
        }
    }
}

impl eframe::App for KtpApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.init_frame_count < 3 {
            self.init_frame_count += 1;
            if self.init_frame_count == 2 {
                ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(true));
            }
            ctx.request_repaint();
        }
        self.poll_bg_events();
        if !self.is_scanning && !self.is_checking_scanner && self.last_scanner_poll.elapsed() >= Duration::from_secs(8) {
            self.refresh_devices(ctx.clone(), true);
        }
        ctx.request_repaint_after(Duration::from_secs(8));
        self.ensure_bg_pattern(ctx);
        self.sync_textures(ctx);

        if self.crop_modal.is_none()
            && self.add_preset_modal.is_none()
            && self.confirm_delete_preset.is_none()
            && self.manual_duplex_modal.is_none()
            && !self.guide_open
        {
            let f2 = ctx.input(|i| i.key_pressed(egui::Key::F2));
            let ctrl_p = ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::P));
            if f2 {
                self.trigger_scan(ctx.clone(), None);
            } else if ctrl_p {
                self.trigger_print(ctx.clone());
            }
            self.handle_dropped_files(ctx);
        }

        self.draw_header(ctx);
        self.draw_statusbar(ctx);
        self.draw_sidebar(ctx);
        self.draw_settings_drawer(ctx);
        self.draw_preview_panel(ctx);

        self.draw_add_preset_modal(ctx);
        self.draw_crop_modal(ctx);
        self.draw_delete_confirm(ctx);
        self.draw_manual_duplex_modal(ctx);
        self.draw_guide_modal(ctx);
    }
}

