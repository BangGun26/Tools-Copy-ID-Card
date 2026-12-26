use image::RgbImage;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::time::{Duration, Instant};
use windows_sys::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetOption, WinHttpSetTimeouts, SECURITY_FLAG_IGNORE_CERT_CN_INVALID,
    SECURITY_FLAG_IGNORE_CERT_DATE_INVALID, SECURITY_FLAG_IGNORE_CERT_WRONG_USAGE,
    SECURITY_FLAG_IGNORE_UNKNOWN_CA, WINHTTP_ACCESS_TYPE_NO_PROXY, WINHTTP_FLAG_SECURE,
    WINHTTP_OPTION_SECURITY_FLAGS, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_LOCATION,
    WINHTTP_QUERY_STATUS_CODE,
};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE,
    KEY_READ, REG_SZ,
};

#[derive(Debug, Clone)]
pub struct EsclCaps {
    pub model: String,
    pub min_w: u32,
    pub max_w: u32,
    pub min_h: u32,
    pub max_h: u32,
    pub dpis: Vec<u32>,
    pub color_modes: Vec<String>,
}

impl Default for EsclCaps {
    fn default() -> Self {
        Self {
            model: "Scanner Network".to_string(),
            min_w: 96,
            max_w: 3510,
            min_h: 96,
            max_h: 5100,
            dpis: vec![100, 200, 300, 600],
            color_modes: vec!["RGB24".to_string(), "Grayscale8".to_string()],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScannerKind {
    Escl,
    Wia { device_id: String },
}

#[derive(Debug, Clone)]
pub struct ScannerInfo {
    pub id: String,
    pub name: String,
    pub host: String,
    pub https: bool,
    pub port: u16,
    pub base_path: String,
    pub caps: EsclCaps,
    pub kind: ScannerKind,
}

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

fn read_reg_sz(hkey: HKEY, value_name: &str) -> Option<String> {
    let wname = to_wide(value_name);
    let mut reg_type: u32 = 0;
    let mut size: u32 = 0;
    let status = unsafe {
        RegQueryValueExW(hkey, wname.as_ptr(), std::ptr::null(), &mut reg_type, std::ptr::null_mut(), &mut size)
    };
    if status != 0 || reg_type != REG_SZ || size < 2 {
        return None;
    }
    let mut buf = vec![0u16; (size as usize) / 2 + 1];
    let status2 = unsafe {
        RegQueryValueExW(
            hkey,
            wname.as_ptr(),
            std::ptr::null(),
            &mut reg_type,
            buf.as_mut_ptr() as *mut u8,
            &mut size,
        )
    };
    if status2 != 0 {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let s = String::from_utf16_lossy(&buf[..len]).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

pub fn discover_network_scanner_ips(saved_ip: &str) -> Vec<String> {
    let mut ips = Vec::new();
    let mut push_ip = |raw: &str| {
        let mut v = raw.trim().to_string();
        if let Some(rest) = v.strip_prefix("https://").or_else(|| v.strip_prefix("http://")) {
            v = rest.split('/').next().unwrap_or("").split(':').next().unwrap_or("").to_string();
        }
        v = v.trim_matches('/').trim().to_string();
        if !v.is_empty() && v != "127.0.0.1" && v != "localhost" && !ips.contains(&v) {
            ips.push(v);
        }
    };

    push_ip(saved_ip);

    let reg_paths: &[(&str, &[&str])] = &[
        (
            r"SYSTEM\CurrentControlSet\Control\Print\Monitors\EpsonNet Print Port\Ports",
            &["IpAddress", "IPAddress", "HostName"],
        ),
        (
            r"SYSTEM\CurrentControlSet\Control\Print\Monitors\Standard TCP/IP Port\Ports",
            &["IPAddress", "HostName"],
        ),
    ];

    for (path, val_names) in reg_paths {
        let wpath = to_wide(path);
        let mut root_key: HKEY = std::ptr::null_mut();
        let rc = unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, wpath.as_ptr(), 0, KEY_READ, &mut root_key) };
        if rc != 0 {
            continue;
        }
        let mut idx: u32 = 0;
        loop {
            let mut name_buf = [0u16; 256];
            let mut name_len: u32 = name_buf.len() as u32;
            let erc = unsafe {
                RegEnumKeyExW(
                    root_key,
                    idx,
                    name_buf.as_mut_ptr(),
                    &mut name_len,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            if erc != 0 {
                break;
            }
            idx += 1;
            let mut sub_key: HKEY = std::ptr::null_mut();
            if unsafe { RegOpenKeyExW(root_key, name_buf.as_ptr(), 0, KEY_READ, &mut sub_key) } == 0 {
                for vn in *val_names {
                    if let Some(val) = read_reg_sz(sub_key, vn) {
                        push_ip(&val);
                    }
                }
                unsafe { RegCloseKey(sub_key) };
            }
        }
        unsafe { RegCloseKey(root_key) };
    }

    ips
}

struct HttpResp {
    status: u32,
    location: Option<String>,
    body: Vec<u8>,
}

fn winhttp_request(
    host: &str,
    port: u16,
    https: bool,
    method: &str,
    path: &str,
    content_type: Option<&str>,
    body: Option<&[u8]>,
    timeout_ms: i32,
) -> Result<HttpResp, String> {
    unsafe {
        let ua = to_wide("EpsonKTPDesktop/2.0");
        let h_session = WinHttpOpen(
            ua.as_ptr(),
            WINHTTP_ACCESS_TYPE_NO_PROXY,
            std::ptr::null(),
            std::ptr::null(),
            0,
        );
        if h_session.is_null() {
            return Err("WinHttpOpen gagal.".into());
        }

        WinHttpSetTimeouts(h_session, timeout_ms, timeout_ms, timeout_ms, timeout_ms);

        let whost = to_wide(host);
        let h_connect = WinHttpConnect(h_session, whost.as_ptr(), port, 0);
        if h_connect.is_null() {
            WinHttpCloseHandle(h_session);
            return Err(format!("Gagal terhubung ke {host}:{port}"));
        }

        let wmethod = to_wide(method);
        let wpath = to_wide(path);
        let flags = if https { WINHTTP_FLAG_SECURE } else { 0 };
        let h_request = WinHttpOpenRequest(
            h_connect,
            wmethod.as_ptr(),
            wpath.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            flags,
        );
        if h_request.is_null() {
            WinHttpCloseHandle(h_connect);
            WinHttpCloseHandle(h_session);
            return Err("WinHttpOpenRequest gagal.".into());
        }

        if https {
            let sec_flags: u32 = SECURITY_FLAG_IGNORE_UNKNOWN_CA
                | SECURITY_FLAG_IGNORE_CERT_CN_INVALID
                | SECURITY_FLAG_IGNORE_CERT_DATE_INVALID
                | SECURITY_FLAG_IGNORE_CERT_WRONG_USAGE;
            WinHttpSetOption(
                h_request,
                WINHTTP_OPTION_SECURITY_FLAGS,
                &sec_flags as *const u32 as *const _,
                std::mem::size_of::<u32>() as u32,
            );
        }

        let headers_wide = content_type.map(|ct| to_wide(&format!("Content-Type: {ct}\r\n")));
        let (hdr_ptr, hdr_len) = match &headers_wide {
            Some(hw) => (hw.as_ptr(), (hw.len() - 1) as u32),
            None => (std::ptr::null(), 0u32),
        };
        let (body_ptr, body_len) = match body {
            Some(b) => (b.as_ptr() as *const _, b.len() as u32),
            None => (std::ptr::null(), 0u32),
        };

        let sent = WinHttpSendRequest(h_request, hdr_ptr, hdr_len, body_ptr, body_len, body_len, 0);
        if sent == 0 {
            WinHttpCloseHandle(h_request);
            WinHttpCloseHandle(h_connect);
            WinHttpCloseHandle(h_session);
            return Err(format!("Tidak dapat mengirim permintaan ke {host}:{port}"));
        }

        if WinHttpReceiveResponse(h_request, std::ptr::null_mut()) == 0 {
            WinHttpCloseHandle(h_request);
            WinHttpCloseHandle(h_connect);
            WinHttpCloseHandle(h_session);
            return Err(format!("Scanner {host} tidak merespons."));
        }

        let mut status: u32 = 0;
        let mut status_len: u32 = std::mem::size_of::<u32>() as u32;
        WinHttpQueryHeaders(
            h_request,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            std::ptr::null(),
            &mut status as *mut u32 as *mut _,
            &mut status_len,
            std::ptr::null_mut(),
        );

        let mut loc_buf = [0u16; 512];
        let mut loc_bytes = (loc_buf.len() * 2) as u32;
        let location = if WinHttpQueryHeaders(
            h_request,
            WINHTTP_QUERY_LOCATION,
            std::ptr::null(),
            loc_buf.as_mut_ptr() as *mut _,
            &mut loc_bytes,
            std::ptr::null_mut(),
        ) != 0
        {
            let chars = (loc_bytes as usize) / 2;
            let s = String::from_utf16_lossy(&loc_buf[..chars.min(loc_buf.len())]);
            let trimmed = s.trim_matches(char::from(0)).trim().to_string();
            if trimmed.is_empty() { None } else { Some(trimmed) }
        } else {
            None
        };

        let mut data = Vec::new();
        loop {
            let mut avail: u32 = 0;
            if WinHttpQueryDataAvailable(h_request, &mut avail) == 0 || avail == 0 {
                break;
            }
            let mut chunk = vec![0u8; avail as usize];
            let mut read: u32 = 0;
            if WinHttpReadData(h_request, chunk.as_mut_ptr() as *mut _, avail, &mut read) == 0 || read == 0 {
                break;
            }
            chunk.truncate(read as usize);
            data.extend_from_slice(&chunk);
        }

        WinHttpCloseHandle(h_request);
        WinHttpCloseHandle(h_connect);
        WinHttpCloseHandle(h_session);

        Ok(HttpResp { status, location, body: data })
    }
}

fn parse_escl_caps(xml_bytes: &[u8]) -> EsclCaps {
    let mut caps = EsclCaps::default();
    let Ok(text) = std::str::from_utf8(xml_bytes) else { return caps; };
    let Ok(doc) = roxmltree::Document::parse(text) else { return caps; };

    if let Some(n) = doc.descendants().find(|n| n.tag_name().name() == "MakeAndModel") {
        if let Some(t) = n.text() {
            let s = t.trim();
            if !s.is_empty() { caps.model = s.to_string(); }
        }
    }

    if let Some(platen) = doc.descendants().find(|n| n.tag_name().name() == "PlatenInputCaps") {
        for (tag, dst) in [
            ("MinWidth", &mut caps.min_w),
            ("MaxWidth", &mut caps.max_w),
            ("MinHeight", &mut caps.min_h),
            ("MaxHeight", &mut caps.max_h),
        ] {
            if let Some(n) = platen.descendants().find(|n| n.tag_name().name() == tag) {
                if let Some(v) = n.text().and_then(|s| s.trim().parse::<u32>().ok()) {
                    *dst = v;
                }
            }
        }

        let mut dpis = Vec::new();
        for n in platen.descendants().filter(|n| n.tag_name().name() == "XResolution") {
            if let Some(v) = n.text().and_then(|s| s.trim().parse::<u32>().ok()) {
                if !dpis.contains(&v) { dpis.push(v); }
            }
        }
        if !dpis.is_empty() { dpis.sort_unstable(); caps.dpis = dpis; }

        let mut cmodes = Vec::new();
        for n in platen.descendants().filter(|n| n.tag_name().name() == "ColorMode") {
            if let Some(t) = n.text().map(|s| s.trim()).filter(|s| !s.is_empty()) {
                if !cmodes.iter().any(|x| x == t) { cmodes.push(t.to_string()); }
            }
        }
        if !cmodes.is_empty() { caps.color_modes = cmodes; }
    }

    caps
}

pub fn probe_escl_host(host: &str) -> Option<ScannerInfo> {
    let h = host.trim().trim_matches('/');
    if h.is_empty() { return None; }
    for (https, port) in [(true, 443u16), (false, 80u16)] {
        if let Ok(resp) = winhttp_request(h, port, https, "GET", "/eSCL/ScannerCapabilities", None, None, 2200) {
            if resp.status == 200 && !resp.body.is_empty() {
                let caps = parse_escl_caps(&resp.body);
                let scheme = if https { "https" } else { "http" };
                return Some(ScannerInfo {
                    id: format!("escl:{scheme}://{h}/eSCL"),
                    name: format!("{} (Network {h})", caps.model),
                    host: h.to_string(),
                    https,
                    port,
                    base_path: "/eSCL".to_string(),
                    caps,
                    kind: ScannerKind::Escl,
                });
            }
        }
    }
    None
}

pub fn list_escl_scanners(saved_ip: &str) -> Vec<ScannerInfo> {
    let mut found = Vec::new();
    for ip in discover_network_scanner_ips(saved_ip) {
        if let Some(info) = probe_escl_host(&ip) {
            if !found.iter().any(|s: &ScannerInfo| s.id == info.id) {
                found.push(info);
            }
        }
    }
    found
}

fn extract_path_from_location(loc: &str, default_base: &str) -> String {
    if let Some(rest) = loc.strip_prefix("https://").or_else(|| loc.strip_prefix("http://")) {
        if let Some(idx) = rest.find('/') {
            return rest[idx..].trim_end_matches('/').to_string();
        }
        return default_base.to_string();
    }
    if loc.starts_with('/') {
        loc.trim_end_matches('/').to_string()
    } else {
        format!("{}/{}", default_base.trim_end_matches('/'), loc.trim_matches('/'))
    }
}

pub fn scan_escl_flatbed(
    scanner: &ScannerInfo,
    dpi: u32,
    scan_w_mm: f32,
    scan_h_mm: f32,
    color_mode: &str,
) -> Result<(RgbImage, u32, String), String> {
    let caps = &scanner.caps;
    let chosen_dpi = caps.dpis.iter().copied().min_by_key(|&d| (d as i32 - dpi as i32).abs()).unwrap_or(300);
    let (w_300, h_300) = if scan_w_mm > 0.0 && scan_h_mm > 0.0 {
        let w = ((scan_w_mm / 25.4) * 300.0).round() as u32;
        let h = ((scan_h_mm / 25.4) * 300.0).round() as u32;
        (w.clamp(caps.min_w, caps.max_w), h.clamp(caps.min_h, caps.max_h))
    } else {
        (caps.max_w, caps.max_h)
    };
    let want_color = if color_mode == "gray" { "Grayscale8" } else { "RGB24" };
    let escl_color = if caps.color_modes.iter().any(|m| m == want_color) { want_color } else { "RGB24" };

    let xml_hq = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<scan:ScanSettings xmlns:scan="http://schemas.hp.com/imaging/escl/2011/05/03" xmlns:pwg="http://www.pwg.org/schemas/2010/12/sm">
  <pwg:Version>2.6</pwg:Version>
  <scan:Intent>TextAndGraphic</scan:Intent>
  <pwg:ScanRegions>
    <pwg:ScanRegion>
      <pwg:ContentRegionUnits>escl:ThreeHundredthsOfInches</pwg:ContentRegionUnits>
      <pwg:XOffset>0</pwg:XOffset>
      <pwg:YOffset>0</pwg:YOffset>
      <pwg:Width>{w_300}</pwg:Width>
      <pwg:Height>{h_300}</pwg:Height>
    </pwg:ScanRegion>
  </pwg:ScanRegions>
  <pwg:InputSource>Platen</pwg:InputSource>
  <pwg:ContentType>TextAndPhoto</pwg:ContentType>
  <scan:ColorMode>{escl_color}</scan:ColorMode>
  <scan:XResolution>{chosen_dpi}</scan:XResolution>
  <scan:YResolution>{chosen_dpi}</scan:YResolution>
  <scan:CompressionFactor>1</scan:CompressionFactor>
  <scan:Sharpen>3</scan:Sharpen>
  <pwg:DocumentFormat>image/jpeg</pwg:DocumentFormat>
</scan:ScanSettings>"#
    );

    let xml_fallback = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<scan:ScanSettings xmlns:scan="http://schemas.hp.com/imaging/escl/2011/05/03" xmlns:pwg="http://www.pwg.org/schemas/2010/12/sm">
  <pwg:Version>2.6</pwg:Version>
  <scan:Intent>Document</scan:Intent>
  <pwg:ScanRegions>
    <pwg:ScanRegion>
      <pwg:ContentRegionUnits>escl:ThreeHundredthsOfInches</pwg:ContentRegionUnits>
      <pwg:XOffset>0</pwg:XOffset>
      <pwg:YOffset>0</pwg:YOffset>
      <pwg:Width>{w_300}</pwg:Width>
      <pwg:Height>{h_300}</pwg:Height>
    </pwg:ScanRegion>
  </pwg:ScanRegions>
  <pwg:InputSource>Platen</pwg:InputSource>
  <scan:ColorMode>{escl_color}</scan:ColorMode>
  <scan:XResolution>{chosen_dpi}</scan:XResolution>
  <scan:YResolution>{chosen_dpi}</scan:YResolution>
  <pwg:DocumentFormat>image/jpeg</pwg:DocumentFormat>
</scan:ScanSettings>"#
    );

    let jobs_path = format!("{}/ScanJobs", scanner.base_path.trim_end_matches('/'));
    let mut resp = winhttp_request(&scanner.host, scanner.port, scanner.https, "POST", &jobs_path, Some("text/xml; charset=utf-8"), Some(xml_hq.as_bytes()), 15_000)?;
    if resp.status == 400 || resp.status == 409 {
        resp = winhttp_request(&scanner.host, scanner.port, scanner.https, "POST", &jobs_path, Some("text/xml; charset=utf-8"), Some(xml_fallback.as_bytes()), 15_000)?;
    }
    if resp.status == 503 {
        return Err("Scanner sedang sibuk memproses tugas lain. Tunggu beberapa detik lalu tekan F2 lagi.".into());
    }
    if resp.status != 201 && resp.status != 200 {
        return Err(format!("Gagal memulai scan network (HTTP {}).", resp.status));
    }

    let loc = resp.location.ok_or_else(|| "Scanner tidak mengembalikan URL job scan (header Location kosong).".to_string())?;
    let job_path = extract_path_from_location(&loc, &jobs_path);
    let doc_path = format!("{job_path}/NextDocument");

    let start = Instant::now();
    let timeout = Duration::from_secs(45);
    let mut last_err = String::new();

    while start.elapsed() < timeout {
        match winhttp_request(&scanner.host, scanner.port, scanner.https, "GET", &doc_path, None, None, 30_000) {
            Ok(doc_resp) => {
                if doc_resp.status == 200 && !doc_resp.body.is_empty() {
                    // Tutup sesi eSCL secara eksplisit agar LCD printer Epson langsung kembali siap
                    // (1) GET NextDocument sekali lagi sesuai spesifikasi eSCL untuk menandai akhir halaman (404 -> Completed)
                    // (2) DELETE job_path sebagai pengaman agar sesi scanner langsung dilepas
                    let _ = winhttp_request(&scanner.host, scanner.port, scanner.https, "GET", &doc_path, None, None, 2500);
                    let _ = winhttp_request(&scanner.host, scanner.port, scanner.https, "DELETE", &job_path, None, None, 2500);
                    let dyn_img = image::load_from_memory(&doc_resp.body).map_err(|e| format!("Gagal membaca gambar hasil scan: {e}"))?;
                    return Ok((dyn_img.to_rgb8(), chosen_dpi, scanner.name.clone()));
                } else if doc_resp.status == 503 || doc_resp.status == 404 {
                    last_err = format!("HTTP {}", doc_resp.status);
                    std::thread::sleep(Duration::from_millis(600));
                } else {
                    let _ = winhttp_request(&scanner.host, scanner.port, scanner.https, "DELETE", &job_path, None, None, 3000);
                    return Err(format!("Gagal mengambil hasil scan (HTTP {}).", doc_resp.status));
                }
            }
            Err(e) => {
                last_err = e;
                std::thread::sleep(Duration::from_millis(600));
            }
        }
    }

    let _ = winhttp_request(&scanner.host, scanner.port, scanner.https, "DELETE", &job_path, None, None, 3000);
    Err(format!("Waktu tunggu habis saat mengambil gambar dari scanner ({last_err})."))
}


// ===== UNIVERSAL WINDOWS WIA SCANNER (USB / LOCAL / WIA NETWORK) =====
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn list_wia_scanners() -> Vec<ScannerInfo> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    let ps_script = r#"
$ErrorActionPreference = 'SilentlyContinue'
$dm = New-Object -ComObject WIA.DeviceManager
if ($null -eq $dm) { exit 0 }
foreach ($d in $dm.DeviceInfos) {
    if ($d.Type -eq 1) {
        $id = $d.DeviceID
        $name = ''
        foreach ($p in $d.Properties) {
            if ($p.Name -eq 'Name') { $name = [string]$p.Value; break }
        }
        if ([string]::IsNullOrWhiteSpace($name)) { $name = 'Scanner USB' }
        Write-Output "$id|$name"
    }
}
"#;
    let out = match Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", ps_script])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).to_string(),
        _ => return Vec::new(),
    };

    let mut found = Vec::new();
    for line in out.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((dev_id, raw_name)) = trimmed.split_once('|') {
            let dev_id = dev_id.trim();
            let raw_name = raw_name.trim();
            if dev_id.is_empty() {
                continue;
            }
            let id = format!("wia:{dev_id}");
            if !found.iter().any(|s: &ScannerInfo| s.id == id) {
                found.push(ScannerInfo {
                    id,
                    name: format!("{raw_name} (USB/WIA)"),
                    host: "USB/WIA".to_string(),
                    https: false,
                    port: 0,
                    base_path: String::new(),
                    caps: EsclCaps {
                        model: raw_name.to_string(),
                        ..EsclCaps::default()
                    },
                    kind: ScannerKind::Wia {
                        device_id: dev_id.to_string(),
                    },
                });
            }
        }
    }
    found
}

pub fn list_all_scanners(saved_ip: &str) -> Vec<ScannerInfo> {
    let mut found = list_escl_scanners(saved_ip);
    for wia in list_wia_scanners() {
        if !found.iter().any(|s| s.id == wia.id) {
            found.push(wia);
        }
    }
    found
}

pub fn scan_wia_flatbed(
    device_id: &str,
    scanner_name: &str,
    dpi: u32,
    scan_w_mm: f32,
    scan_h_mm: f32,
    color_mode: &str,
) -> Result<(RgbImage, u32, String), String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let tmp_path = std::env::temp_dir().join(format!("idcard_wia_{}_{ts}.img", std::process::id()));
    let tmp_str = tmp_path.to_string_lossy().to_string();
    let intent: i32 = if color_mode == "gray" { 2 } else { 1 };
    let target_dpi: u32 = dpi.clamp(150, 600);

    let esc_dev = device_id.replace('\'', "''");
    let esc_tmp = tmp_str.replace('\'', "''");

    let ps_script = format!(
        r#"
$ErrorActionPreference = 'Stop'
$dm = New-Object -ComObject WIA.DeviceManager
$info = $null
foreach ($d in $dm.DeviceInfos) {{
    if ($d.DeviceID -eq '{esc_dev}') {{ $info = $d; break }}
}}
if ($null -eq $info) {{ throw 'Scanner USB/WIA tidak ditemukan. Pastikan kabel USB terpasang dan scanner menyala.' }}
$dev = $info.Connect()
$item = $dev.Items.Item(1)

function Set-WiaProp($props, $id, $val) {{
    try {{
        foreach ($p in $props) {{
            if ($p.PropertyID -eq $id) {{
                $v = $val
                if ($p.SubType -eq 1) {{
                    if ($v -lt $p.SubTypeMin) {{ $v = $p.SubTypeMin }}
                    if ($v -gt $p.SubTypeMax) {{ $v = $p.SubTypeMax }}
                }}
                $p.Value = $v
                return $p.Value
            }}
        }}
    }} catch {{}}
    return $null
}}

$actualDpi = Set-WiaProp $item.Properties 6147 {target_dpi}
if ($null -eq $actualDpi) {{ $actualDpi = Set-WiaProp $item.Properties 6147 300 }}
if ($null -eq $actualDpi) {{ $actualDpi = 300 }}
$null = Set-WiaProp $item.Properties 6148 $actualDpi
$null = Set-WiaProp $item.Properties 6146 {intent}
$null = Set-WiaProp $item.Properties 6149 0
$null = Set-WiaProp $item.Properties 6150 0

if ({scan_w_mm} -gt 0 -and {scan_h_mm} -gt 0) {{
    $wPx = [int][Math]::Round(({scan_w_mm} / 25.4) * [double]$actualDpi)
    $hPx = [int][Math]::Round(({scan_h_mm} / 25.4) * [double]$actualDpi)
    $null = Set-WiaProp $item.Properties 6151 $wPx
    $null = Set-WiaProp $item.Properties 6152 $hPx
}}

$img = $null
try {{
    $img = $item.Transfer('{{B96B3CAE-0728-11D3-9D7B-0000F81EF32E}}')
}} catch {{
    $img = $item.Transfer('{{B96B3CAB-0728-11D3-9D7B-0000F81EF32E}}')
}}
if (Test-Path -LiteralPath '{esc_tmp}') {{ Remove-Item -LiteralPath '{esc_tmp}' -Force }}
$img.SaveFile('{esc_tmp}')
Write-Output "ACTUAL_DPI=$actualDpi"
"#
    );

    let output = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", &ps_script])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("Gagal menjalankan layanan scan WIA: {e}"))?;

    if !output.status.success() {
        let _ = std::fs::remove_file(&tmp_path);
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            "Scanner USB/WIA gagal memindai. Pastikan scanner menyala dan tidak sedang dipakai aplikasi lain.".into()
        } else {
            format!("Scan WIA gagal: {}", stderr.lines().next().unwrap_or(&stderr))
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let actual_dpi = stdout
        .lines()
        .find_map(|l| l.strip_prefix("ACTUAL_DPI="))
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(target_dpi);

    let bytes_res = std::fs::read(&tmp_path).map_err(|e| format!("Gagal membaca file hasil scan WIA: {e}"));
    let _ = std::fs::remove_file(&tmp_path);
    let bytes = bytes_res?;
    let dyn_img = image::load_from_memory(&bytes).map_err(|e| format!("Gagal mendekode gambar hasil scan WIA: {e}"))?;
    let rgb = dyn_img.to_rgb8();
    Ok((rgb, actual_dpi, scanner_name.to_string()))
}

pub fn scan_flatbed(
    scanner: &ScannerInfo,
    dpi: u32,
    scan_w_mm: f32,
    scan_h_mm: f32,
    color_mode: &str,
) -> Result<(RgbImage, u32, String), String> {
    match &scanner.kind {
        ScannerKind::Escl => scan_escl_flatbed(scanner, dpi, scan_w_mm, scan_h_mm, color_mode),
        ScannerKind::Wia { device_id } => {
            scan_wia_flatbed(device_id, &scanner.name, dpi, scan_w_mm, scan_h_mm, color_mode)
        }
    }
}
