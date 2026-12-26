use crate::config::{paper_spec, CARD_H_MM, CARD_W_MM};
use crate::imaging::compute_sheet_metrics;
use image::RgbImage;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use windows_sys::Win32::Foundation::POINT;
use windows_sys::Win32::Graphics::Gdi::{
    CreateDCW, CreatePen, DeleteDC, DeleteObject, GetDeviceCaps, LineTo, MoveToEx, SelectObject, SetStretchBltMode, StretchDIBits, BITMAPINFO, PS_SOLID,
    BITMAPINFOHEADER, BI_RGB, DEVMODEW, DIB_RGB_COLORS, DM_DUPLEX, DM_ORIENTATION, DM_PAPERLENGTH,
    DM_PAPERSIZE, DM_PAPERWIDTH, HALFTONE, LOGPIXELSX, LOGPIXELSY, PHYSICALOFFSETX,
    PHYSICALOFFSETY, SRCCOPY,
};
use windows_sys::Win32::Graphics::Printing::{
    ClosePrinter, DocumentPropertiesW, EnumPrintersW, GetDefaultPrinterW, GetPrinterW, OpenPrinterW,
    PRINTER_ENUM_CONNECTIONS, PRINTER_ENUM_LOCAL, PRINTER_INFO_2W, PRINTER_INFO_4W,
};
use windows_sys::Win32::Storage::Xps::{
    DeviceCapabilitiesW, EndDoc, EndPage, StartDocW, StartPage, DC_DUPLEX, DC_PAPERS,
    DC_PAPERSIZE, DOCINFOW,
};

const DMORIENT_PORTRAIT: i16 = 1;
const DMDUP_SIMPLEX: i16 = 1;
const DMDUP_VERTICAL: i16 = 2;
const DM_OUT_BUFFER: u32 = 2;
const DM_IN_PROMPT: u32 = 4;
const DM_IN_BUFFER: u32 = 8;

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

unsafe fn wide_ptr_to_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while *ptr.add(len) != 0 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
}

pub fn is_virtual_printer(name: &str) -> bool {
    let u = name.to_ascii_uppercase();
    u.contains("PDF")
        || u.contains("XPS")
        || u.contains("ONENOTE")
        || u.contains("FAX")
        || u.contains("PRINT TO FILE")
        || u.contains("SNAGIT")
}

pub fn get_default_windows_printer() -> Option<String> {
    unsafe {
        let mut len: u32 = 0;
        GetDefaultPrinterW(std::ptr::null_mut(), &mut len);
        if len == 0 {
            return None;
        }
        let mut buf = vec![0u16; len as usize];
        if GetDefaultPrinterW(buf.as_mut_ptr(), &mut len) == 0 {
            return None;
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let s = String::from_utf16_lossy(&buf[..end]).trim().to_string();
        if s.is_empty() { None } else { Some(s) }
    }
}

pub fn list_windows_printers() -> Vec<String> {
    unsafe {
        let flags = PRINTER_ENUM_LOCAL | PRINTER_ENUM_CONNECTIONS;
        let mut needed: u32 = 0;
        let mut returned: u32 = 0;
        EnumPrintersW(flags, std::ptr::null(), 4, std::ptr::null_mut(), 0, &mut needed, &mut returned);
        if needed == 0 {
            return Vec::new();
        }
        let mut buf = vec![0u8; needed as usize];
        if EnumPrintersW(flags, std::ptr::null(), 4, buf.as_mut_ptr(), needed, &mut needed, &mut returned) == 0 {
            return Vec::new();
        }
        let infos = std::slice::from_raw_parts(buf.as_ptr() as *const PRINTER_INFO_4W, returned as usize);
        let mut physical = Vec::new();
        let mut virtuals = Vec::new();
        for info in infos {
            let name = wide_ptr_to_string(info.pPrinterName);
            if !name.is_empty() {
                if is_virtual_printer(&name) {
                    virtuals.push(name);
                } else {
                    physical.push(name);
                }
            }
        }
        physical.extend(virtuals);
        physical
    }
}

fn get_printer_port(hprinter: *mut std::ffi::c_void) -> String {
    unsafe {
        let mut needed: u32 = 0;
        GetPrinterW(hprinter, 2, std::ptr::null_mut(), 0, &mut needed);
        if needed == 0 {
            return String::new();
        }
        let mut buf = vec![0u8; needed as usize];
        if GetPrinterW(hprinter, 2, buf.as_mut_ptr(), needed, &mut needed) == 0 {
            return String::new();
        }
        let info = &*(buf.as_ptr() as *const PRINTER_INFO_2W);
        wide_ptr_to_string(info.pPortName)
    }
}

pub fn printer_supports_duplex(printer_name: &str) -> bool {
    if printer_name.trim().is_empty() {
        return false;
    }
    unsafe {
        let wp = to_wide(printer_name);
        let mut hprinter: *mut std::ffi::c_void = std::ptr::null_mut();
        if OpenPrinterW(wp.as_ptr(), &mut hprinter, std::ptr::null()) == 0 {
            return false;
        }
        let port_name = get_printer_port(hprinter);
        ClosePrinter(hprinter);
        let wport = to_wide(&port_name);
        let res = DeviceCapabilitiesW(
            wp.as_ptr(),
            wport.as_ptr(),
            DC_DUPLEX as u16,
            std::ptr::null_mut(),
            std::ptr::null(),
        );
        res == 1
    }
}

fn find_paper_id(printer_name: &str, port_name: &str, paper_size: &str) -> Option<i16> {
    let spec = paper_spec(paper_size);
    let target_w = (spec.w_mm * 10.0).round() as i32; // satuan 0.1 mm
    let target_h = (spec.h_mm * 10.0).round() as i32;

    unsafe {
        let wp = to_wide(printer_name);
        let wport = to_wide(port_name);
        let n_ids = DeviceCapabilitiesW(wp.as_ptr(), wport.as_ptr(), DC_PAPERS as u16, std::ptr::null_mut(), std::ptr::null());
        let n_sz = DeviceCapabilitiesW(wp.as_ptr(), wport.as_ptr(), DC_PAPERSIZE as u16, std::ptr::null_mut(), std::ptr::null());
        if n_ids <= 0 || n_sz <= 0 || n_ids != n_sz {
            return None;
        }
        let count = n_ids as usize;
        let mut ids = vec![0u16; count];
        let mut sizes = vec![POINT { x: 0, y: 0 }; count];
        DeviceCapabilitiesW(wp.as_ptr(), wport.as_ptr(), DC_PAPERS as u16, ids.as_mut_ptr(), std::ptr::null());
        DeviceCapabilitiesW(wp.as_ptr(), wport.as_ptr(), DC_PAPERSIZE as u16, sizes.as_mut_ptr() as *mut u16, std::ptr::null());

        for (id, sz) in ids.iter().zip(sizes.iter()) {
            if (sz.x - target_w).abs() <= 25 && (sz.y - target_h).abs() <= 25 {
                return Some(*id as i16);
            }
        }
        None
    }
}

fn build_devmode_bytes(
    printer_name: &str,
    paper_size: &str,
    duplex: bool,
    base: Option<&[u8]>,
    prompt: bool,
) -> Result<Vec<u8>, String> {
    let spec = paper_spec(paper_size);
    unsafe {
        let wp = to_wide(printer_name);
        let mut hprinter: *mut std::ffi::c_void = std::ptr::null_mut();
        if OpenPrinterW(wp.as_ptr(), &mut hprinter, std::ptr::null()) == 0 {
            return Err(format!("Gagal membuka printer '{printer_name}'."));
        }

        let port_name = get_printer_port(hprinter);
        let dm_size = DocumentPropertiesW(
            std::ptr::null_mut(),
            hprinter,
            wp.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null(),
            0,
        );
        if dm_size <= 0 {
            ClosePrinter(hprinter);
            return Err("Gagal membaca ukuran DEVMODE printer.".into());
        }

        let mut buf = if let Some(b) = base {
            if b.len() >= dm_size as usize {
                b.to_vec()
            } else {
                vec![0u8; dm_size as usize]
            }
        } else {
            vec![0u8; dm_size as usize]
        };

        if base.is_none() {
            let rc = DocumentPropertiesW(
                std::ptr::null_mut(),
                hprinter,
                wp.as_ptr(),
                buf.as_mut_ptr() as *mut DEVMODEW,
                std::ptr::null(),
                DM_OUT_BUFFER,
            );
            if rc < 0 {
                ClosePrinter(hprinter);
                return Err("Gagal mengambil konfigurasi default printer.".into());
            }
        }

        let dm = &mut *(buf.as_mut_ptr() as *mut DEVMODEW);
        dm.Anonymous1.Anonymous1.dmOrientation = DMORIENT_PORTRAIT as i16;
        dm.dmFields |= DM_ORIENTATION;

        if let Some(pid) = find_paper_id(printer_name, &port_name, paper_size) {
            dm.Anonymous1.Anonymous1.dmPaperSize = pid;
            dm.dmFields |= DM_PAPERSIZE;
        } else {
            dm.Anonymous1.Anonymous1.dmPaperSize = spec.dm_paper_id;
            dm.Anonymous1.Anonymous1.dmPaperWidth = (spec.w_mm * 10.0).round() as i16;
            dm.Anonymous1.Anonymous1.dmPaperLength = (spec.h_mm * 10.0).round() as i16;
            dm.dmFields |= DM_PAPERSIZE | DM_PAPERWIDTH | DM_PAPERLENGTH;
        }

        dm.dmDuplex = if duplex { DMDUP_VERTICAL as i16 } else { DMDUP_SIMPLEX as i16 };
        dm.dmFields |= DM_DUPLEX;

        let mode = if prompt {
            DM_IN_BUFFER | DM_OUT_BUFFER | DM_IN_PROMPT
        } else {
            DM_IN_BUFFER | DM_OUT_BUFFER
        };
        let rc2 = DocumentPropertiesW(
            std::ptr::null_mut(),
            hprinter,
            wp.as_ptr(),
            buf.as_mut_ptr() as *mut DEVMODEW,
            buf.as_ptr() as *const DEVMODEW,
            mode,
        );
        ClosePrinter(hprinter);

        if prompt && rc2 != 1 {
            return Err("CANCELLED".into());
        }
        Ok(buf)
    }
}

pub fn open_printer_properties(
    printer_name: &str,
    paper_size: &str,
    duplex: bool,
    base: Option<&[u8]>,
) -> Result<Option<Vec<u8>>, String> {
    match build_devmode_bytes(printer_name, paper_size, duplex, base, true) {
        Ok(dm) => Ok(Some(dm)),
        Err(e) if e == "CANCELLED" => Ok(None),
        Err(e) => Err(e),
    }
}

pub struct PagePrintSpec<'a> {
    pub cards: Vec<Option<&'a RgbImage>>,
    pub off_x_mm: f32,
    pub off_y_mm: f32,
    pub draw_crop_marks: bool,
}

fn rgb_to_bgr24_dib(img: &RgbImage) -> (BITMAPINFO, Vec<u8>) {
    let w = img.width() as usize;
    let h = img.height() as usize;
    let stride = (w * 3 + 3) & !3;
    let mut dib = vec![0u8; stride * h];
    let raw = img.as_raw();
    for y in 0..h {
        let src_row = &raw[y * w * 3..(y + 1) * w * 3];
        let dst_row = &mut dib[y * stride..y * stride + w * 3];
        for x in 0..w {
            dst_row[x * 3] = src_row[x * 3 + 2];
            dst_row[x * 3 + 1] = src_row[x * 3 + 1];
            dst_row[x * 3 + 2] = src_row[x * 3];
        }
    }
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w as i32,
            biHeight: -(h as i32),
            biPlanes: 1,
            biBitCount: 24,
            biCompression: BI_RGB,
            biSizeImage: dib.len() as u32,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        bmiColors: [unsafe { std::mem::zeroed() }],
    };
    (bmi, dib)
}

pub fn print_pages_gdi(
    printer_name: &str,
    pages: &[PagePrintSpec],
    interval_mm: f32,
    paper_size: &str,
    duplex: bool,
    custom_devmode: Option<&[u8]>,
) -> Result<(), String> {
    let spec_paper = paper_spec(paper_size);
    let dm_bytes = build_devmode_bytes(printer_name, paper_size, duplex, custom_devmode, false)?;

    unsafe {
        let driver = to_wide("WINSPOOL");
        let device = to_wide(printer_name);
        let hdc = CreateDCW(
            driver.as_ptr(),
            device.as_ptr(),
            std::ptr::null(),
            dm_bytes.as_ptr() as *const DEVMODEW,
        );
        if hdc.is_null() {
            return Err(format!("Gagal membuat Printer DC untuk '{printer_name}'."));
        }

        let dpi_x = GetDeviceCaps(hdc, LOGPIXELSX as i32).max(72) as f32;
        let dpi_y = GetDeviceCaps(hdc, LOGPIXELSY as i32).max(72) as f32;
        let phys_off_x = GetDeviceCaps(hdc, PHYSICALOFFSETX as i32);
        let phys_off_y = GetDeviceCaps(hdc, PHYSICALOFFSETY as i32);

        let (gap, margin_x, margin_y) = compute_sheet_metrics(interval_mm, paper_size);
        let card_w_px = ((CARD_W_MM / 25.4) * dpi_x).round() as i32;
        let card_h_px = ((CARD_H_MM / 25.4) * dpi_y).round() as i32;

        let doc_name = to_wide("Tools Copy ID Card Universal");
        let doc_info = DOCINFOW {
            cbSize: std::mem::size_of::<DOCINFOW>() as i32,
            lpszDocName: doc_name.as_ptr(),
            lpszOutput: std::ptr::null(),
            lpszDatatype: std::ptr::null(),
            fwType: 0,
        };

        if StartDocW(hdc, &doc_info) <= 0 {
            DeleteDC(hdc);
            return Err("StartDocW gagal memulai pekerjaan cetak.".into());
        }

        for spec in pages {
            if StartPage(hdc) <= 0 {
                EndDoc(hdc);
                DeleteDC(hdc);
                return Err("StartPage gagal.".into());
            }
            SetStretchBltMode(hdc, HALFTONE as i32);

            for r in 0..spec_paper.rows {
                for c in 0..spec_paper.cols {
                    let idx = r * spec_paper.cols + c;
                    if let Some(Some(card)) = spec.cards.get(idx) {
                        let (bmi, dib) = rgb_to_bgr24_dib(card);
                        let x_mm = margin_x + (c as f32) * (CARD_W_MM + gap) + spec.off_x_mm;
                        let y_mm = margin_y + (r as f32) * (CARD_H_MM + gap) + spec.off_y_mm;
                        let x_px = ((x_mm / 25.4) * dpi_x).round() as i32 - phys_off_x;
                        let y_px = ((y_mm / 25.4) * dpi_y).round() as i32 - phys_off_y;

                        StretchDIBits(
                            hdc,
                            x_px,
                            y_px,
                            card_w_px,
                            card_h_px,
                            0,
                            0,
                            card.width() as i32,
                            card.height() as i32,
                            dib.as_ptr() as *const _,
                            &bmi,
                            DIB_RGB_COLORS,
                            SRCCOPY,
                        );

                        if spec.draw_crop_marks {
                            let off_mm = if gap < 1.5 { 0.2 } else { (gap * 0.15).clamp(0.4, 0.8) };
                            let len_mm = if gap < 1.5 { 1.5 } else { (gap * 0.32).clamp(1.2, 3.0) };
                            let ox = ((off_mm / 25.4) * dpi_x).round().max(1.0) as i32;
                            let oy = ((off_mm / 25.4) * dpi_y).round().max(1.0) as i32;
                            let lx = ((len_mm / 25.4) * dpi_x).round().max(2.0) as i32;
                            let ly = ((len_mm / 25.4) * dpi_y).round().max(2.0) as i32;
                            let pen_w = ((0.18 / 25.4) * dpi_x).round().max(1.0) as i32;
                            // Neutral medium-dark grey RGB(90, 90, 90) -> 0x005A5A5A
                            let pen = CreatePen(PS_SOLID as i32, pen_w, 0x005A_5A5A);
                            let old_obj = SelectObject(hdc, pen);

                            let x0 = x_px;
                            let y0 = y_px;
                            let x1 = x_px + card_w_px;
                            let y1 = y_px + card_h_px;

                            let segs = [
                                // Top-Left
                                (x0 - ox - lx, y0, x0 - ox, y0),
                                (x0, y0 - oy - ly, x0, y0 - oy),
                                // Top-Right
                                (x1 + ox, y0, x1 + ox + lx, y0),
                                (x1, y0 - oy - ly, x1, y0 - oy),
                                // Bottom-Left
                                (x0 - ox - lx, y1, x0 - ox, y1),
                                (x0, y1 + oy, x0, y1 + oy + ly),
                                // Bottom-Right
                                (x1 + ox, y1, x1 + ox + lx, y1),
                                (x1, y1 + oy, x1, y1 + oy + ly),
                            ];
                            for (ax, ay, bx, by) in segs {
                                MoveToEx(hdc, ax, ay, std::ptr::null_mut());
                                LineTo(hdc, bx, by);
                            }

                            SelectObject(hdc, old_obj);
                            DeleteObject(pen);
                        }
                    }
                }
            }
            EndPage(hdc);
        }

        EndDoc(hdc);
        DeleteDC(hdc);
    }

    Ok(())
}