use serde::{Deserialize, Serialize};
use std::path::PathBuf;


pub const APP_VERSION: &str = "V1.0.0";
pub const APP_AUTHOR: &str = "ProgrammerAbalAbal ( Bang Gugun )";

pub const CARD_W_MM: f32 = 86.0;
pub const CARD_H_MM: f32 = 56.0;
pub const CARD_RATIO: f32 = CARD_W_MM / CARD_H_MM;


#[derive(Debug, Clone, Copy)]
pub struct PaperSpec {
    pub w_in: f32,
    pub h_in: f32,
    pub w_mm: f32,
    pub h_mm: f32,
    pub rows: usize,
    pub cols: usize,
    pub dm_paper_id: i16,
    pub label: &'static str,
}

pub fn paper_spec(paper_size: &str) -> PaperSpec {
    if paper_size.eq_ignore_ascii_case("a4") {
        PaperSpec {
            w_in: 8.2677,
            h_in: 11.6929,
            w_mm: 210.0,
            h_mm: 297.0,
            rows: 4,
            cols: 2,
            dm_paper_id: 9, // DMPAPER_A4
            label: "A4 (8 Kartu)",
        }
    } else {
        PaperSpec {
            w_in: 8.5,
            h_in: 13.0,
            w_mm: 215.9,
            h_mm: 330.2,
            rows: 5,
            cols: 2,
            dm_paper_id: 14, // DMPAPER_FOLIO
            label: "F4 (10 Kartu)",
        }
    }
}

pub const PRINT_DPI: u32 = 300;
pub const OUT_W: u32 = 1016; // round(86.0 / 25.4 * 300)
pub const OUT_H: u32 = 661;  // round(56.0 / 25.4 * 300)

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PresetEntry {
    pub id: String,
    pub name: String,
    pub filename: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub package_mode: String,        // "single" | "double"
    pub default_back_id: Option<String>,
    pub selected_back_a: Option<String>,
    pub selected_back_b: Option<String>,
    pub scanner_device_id: String,
    pub scanner_network_ip: String,
    pub scan_gap_x: f32,
    pub scan_gap_y: f32,
    pub scan_orientation: String,    // "landscape" | "portrait" | "a4"
    pub scan_color_mode: String,     // "color" | "gray"
    pub scan_auto_crop_modal: bool,
    pub printer_name: String,
    pub paper_size: String,          // "f4" | "a4"
    pub print_mode: String,          // "duplex" | "front_only" | "back_only"
    pub grayscale: bool,
    pub apply_filter_to_back: bool,
    pub filter_preset: String,       // "original" | "clean" | "faded" | "sharp"
    pub brightness: i32,
    pub contrast: i32,
    pub sharpness: i32,
    pub interval_mm: f32,
    pub offset_x_mm: f32,
    pub offset_y_mm: f32,
    pub show_crop_marks: bool,
    pub crop_marks_front_only: bool,
    pub preview_zoom: i32,
    pub ui_theme: String,            // "light" | "dark" | "classic"
    pub ui_lang: String,             // "id" | "en"
    pub show_guide_on_startup: bool,
    pub presets: Vec<PresetEntry>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            package_mode: "single".to_string(),
            default_back_id: None,
            selected_back_a: None,
            selected_back_b: None,
            scanner_device_id: String::new(),
            scanner_network_ip: String::new(),
            scan_gap_x: 0.5,
            scan_gap_y: 0.5,
            scan_orientation: "landscape".to_string(),
            scan_color_mode: "color".to_string(),
            scan_auto_crop_modal: true,
            printer_name: String::new(),
            paper_size: "f4".to_string(),
            print_mode: "duplex".to_string(),
            grayscale: true,
            apply_filter_to_back: true,
            filter_preset: "eco_text".to_string(),
            brightness: 108,
            contrast: 128,
            sharpness: 165,
            interval_mm: 10.0,
            offset_x_mm: 0.0,
            offset_y_mm: 0.0,
            show_crop_marks: false,
            crop_marks_front_only: true,
            preview_zoom: 62,
            ui_theme: "light".to_string(),
            ui_lang: "id".to_string(),
            show_guide_on_startup: true,
            presets: Vec::new(),
        }
    }
}

pub fn app_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn data_dir() -> PathBuf {
    app_dir().join("data_id_card_universal")
}

pub fn presets_dir() -> PathBuf {
    data_dir().join("presets")
}

pub fn config_file() -> PathBuf {
    data_dir().join("config.json")
}

impl AppConfig {
    pub fn load() -> Self {
        let path = config_file();
        if let Ok(txt) = std::fs::read_to_string(&path) {
            if let Ok(mut cfg) = serde_json::from_str::<AppConfig>(&txt) {
                cfg.interval_mm = cfg.interval_mm.clamp(0.0, 14.0);
                cfg.preview_zoom = cfg.preview_zoom.clamp(35, 130);
                return cfg;
            }
        }
        Self::default()
    }

    pub fn save(&self) {
        let _ = std::fs::create_dir_all(data_dir());
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(config_file(), json);
        }
    }

    pub fn apply_filter_preset(&mut self, name: &str) {
        self.filter_preset = name.to_string();
        match name {
            "original" => {
                self.brightness = 100;
                self.contrast = 100;
                self.sharpness = 100;
                self.grayscale = false;
            }
            "ktp_clean" => {
                // Hapus latar biru/pola KTP-el ke putih murni + teks & QR super tajam
                self.brightness = 110;
                self.contrast = 135;
                self.sharpness = 180;
                self.grayscale = true;
            }
            "faded" => {
                // Tebalkan tulisan kartu pudar sambil tetap bersihkan latar
                self.brightness = 102;
                self.contrast = 152;
                self.sharpness = 185;
                self.grayscale = true;
            }
            "clean" => {
                // Gradasi foto wajah lebih halus
                self.brightness = 105;
                self.contrast = 118;
                self.sharpness = 135;
                self.grayscale = true;
            }
            _ => {
                // "eco_text": Hemat tinta (latar -> putih 255 = 0% tinta) & teks sangat jelas
                self.brightness = 108;
                self.contrast = 128;
                self.sharpness = 165;
                self.grayscale = true;
            }
        }
    }
}