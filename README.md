# Tools Copy ID Card Universal

Aplikasi desktop Windows native (dibangun dengan **Rust**) untuk memindai (*scan*), mengedit, dan mencetak kartu identitas (KTP, SIM, Kartu Pelajar, NPWP, dan kartu standar ID-1 lainnya) secara cepat, presisi, dan hemat tinta.

- **Versi Rilis**: `V1.0.0`
- **Pembuat**: ProgrammerAbalAbal (Bang Gugun)
- **Platform**: Windows 10 / 11 (64-bit)

## Fitur Utama

- **Scanner USB & Jaringan**: Mendukung pemindaian langsung via **USB (WIA)** dan **Network Scanner (eSCL)** dengan deteksi otomatis serta tombol pintas `F2`.
- **Mode Cetak Fleksibel**:
  - **1 Kartu (Depan & Belakang)** untuk cetak bolak-balik atau banyak salinan dalam 1 lembar.
  - **2 Kartu Sekaligus (Kartu A & Kartu B)** untuk efisiensi kertas.
- **Drag & Drop Gambar**: Seret file gambar langsung ke area Kartu Depan, Kartu Belakang, Kartu A, atau Kartu B.
- **Edit & Crop Interaktif**: Pemotongan cepat, kalibrasi area scan (`Pojok X / Y`), dan panduan visual peletakan kartu di kaca scanner.
- **Filter & Ketajaman Cetak**: Preset **Hemat Tinta**, **KTP Bersih**, **Pudar**, **Halus**, dan **Asli**, plus mode **Hitam-Putih (Grayscale)** serta pengaturan Kecerahan, Kontras, dan Ketajaman.
- **Tata Letak Kertas & Kalibrasi**:
  - Mendukung kertas **F4 (10 Kartu)** dan **A4 (8 Kartu)**.
  - Dukungan **Auto-Duplex** otomatis.
  - **Garis Bantu Potong (Crop Marks)** tipis di sudut kartu untuk memudahkan pemotongan dengan *paper cutter* atau gunting.
- **Dual Bahasa**: Tersedia dalam **Bahasa Indonesia** dan **English**.

## Cara Menggunakan (Siap Pakai)

1. Unduh file `Tools Copy ID Card Universal.exe` dari halaman **Releases** (`v1.0.0`).
2. Jalankan langsung tanpa perlu instalasi (*portable*).
3. Konfigurasi lokal tersimpan otomatis di folder `data_id_card_universal/` di sebelah file `.exe`.

## Cara Build dari Source Code

Pastikan [Rust](https://www.rust-lang.org/tools/install) (MSVC toolchain Windows) sudah terpasang, lalu jalankan:

```powershell
cd rust_app
cargo build --release
```

File hasil kompilasi akan berada di `rust_app/target/release/`.

## Struktur Proyek

```text
.
├── rust_app/
│   ├── assets/          # Ikon aplikasi & gambar panduan scan (ID & EN)
│   ├── src/
│   │   ├── main.rs      # Entry point aplikasi
│   │   ├── app.rs       # Antarmuka (UI) & alur utama
│   │   ├── scanner.rs   # Integrasi scanner USB (WIA) & Network (eSCL)
│   │   ├── imaging.rs   # Pemrosesan gambar, filter & crop
│   │   ├── printer.rs   # Layout cetak F4/A4, Auto-Duplex & Crop Marks
│   │   └── config.rs    # Penyimpanan pengaturan & preset lokal
│   ├── build.rs
│   ├── app.rc
│   └── Cargo.toml
├── .gitignore
├── LICENSE
└── README.md
```

## Lisensi

Proyek ini dirilis di bawah lisensi [MIT](LICENSE) © 2026 **ProgrammerAbalAbal (Bang Gugun)**.