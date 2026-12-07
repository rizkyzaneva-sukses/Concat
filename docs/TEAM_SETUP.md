# Panduan Distribusi Tim Concat (Auto-Update, Android Signing, Brand Kit & Custom Server)

Panduan praktis ini menjelaskan cara merilis versi baru Concat untuk tim (Windows, macOS, Linux, dan Android), mengatur tanda tangan APK agar update Android tidak perlu uninstall, membagikan aset Brand Kit tim secara terpusat, serta menjalankan server update sendiri.

---

## 1. Cara Membuat Rilis Baru & Memicu Notifikasi Auto-Update

Workflow GitHub Actions (`.github/workflows/release.yml`) otomatis membangun installer desktop dan APK Android lalu membuat **Draft Release** lengkap dengan `manifest.json` dan `SHA256SUMS`.

### Langkah rilis

1. **Pastikan versi di `src/Cargo.toml` sesuai tag yang akan dibuat**, misalnya:
   ```toml
   [workspace.package]
   version = "0.2.14"
   ```
   > **Catatan:** Job `check` di `release.yml` menolak tag jika angkanya berbeda dari `version` di `src/Cargo.toml`.

2. **Commit perubahan ke branch utama (`main`), buat tag, lalu push tag:**
   ```bash
   git add src/Cargo.toml
   git commit -m "chore: bump version to 0.2.14"
   git push origin main

   git tag v0.2.14
   git push origin v0.2.14
   ```

3. **Tunggu GitHub Actions (`Release`) selesai** membangun semua target (Windows, macOS, Linux, Android) dan membuat **Draft Release** di halaman **Releases** repositori `rizkyzaneva-sukses/Concat`.

4. **Review & Publish Draft Release:**
   - Buka **GitHub → Releases** pada repositori `rizkyzaneva-sukses/Concat`.
   - Klik ikon **Edit** pada Draft Release `Concat v0.2.14`.
   - Rapikan catatan rilis (*changelog*) pada kolom deskripsi (`body`) — isi kolom ini yang akan tampil langsung di bagian **"Apa yang baru"** pada aplikasi Windows/Desktop dan Android.
   - Pastikan **Set as a pre-release** tidak dicentang (rilis `draft` atau `prerelease` diabaikan oleh auto-updater).
   - Klik **Publish release**.

Begitu dipublish, seluruh perangkat tim (Windows & Android) yang menjalankan versi lebih lama akan otomatis mendeteksi versi baru saat startup atau ketika menekan **Cek Update** di Pengaturan, menampilkan changelog, mengunduh installer/APK, memverifikasi SHA-256, dan memasangnya dengan 1 klik.

---

## 2. Setup `ANDROID_KEYSTORE` di GitHub Secrets

Android hanya mengizinkan pemasangan APK baru menimpa versi lama **tanpa uninstall** jika kedua APK ditandatangani dengan **keystore yang sama**. Tanpa secret ini, CI memakai kunci sementara sehingga anggota tim akan mendapat error *"App not installed / package conflicts"* saat update.

### A. Buat Keystore Rilis (cukup sekali, simpan baik-baik!)

```bash
keytool -genkeypair -v \
  -keystore concat-release.jks \
  -alias concat-release \
  -keyalg RSA \
  -keysize 2048 \
  -validity 10000
```

> **Penting:** Simpan file `concat-release.jks` dan password-nya di password manager tim (1Password/Bitwarden). **Jangan pernah commit file `.jks` ke Git.**

### B. Encode Keystore ke Base64

**Windows (PowerShell):**
```powershell
[Convert]::ToBase64String([IO.File]::ReadAllBytes("concat-release.jks")) | Set-Clipboard
```

**macOS / Linux:**
```bash
base64 -w 0 concat-release.jks   # Linux
base64 -i concat-release.jks     # macOS
```

### C. Tambahkan ke GitHub Repository Secrets

Buka **GitHub → Settings → Secrets and variables → Actions → New repository secret**, lalu tambahkan:

| Secret | Wajib? | Isi |
| --- | --- | --- |
| `ANDROID_KEYSTORE` | **Ya** | String Base64 dari `concat-release.jks` |
| `ANDROID_KEYSTORE_PASSWORD` | **Ya** | Password keystore (`-storepass`) |
| `ANDROID_KEY_ALIAS` | Opsional | Alias key, misalnya `concat-release` (jika kosong, CI mengambil key pertama di keystore) |
| `ANDROID_KEY_PASSWORD` | Opsional | Password key jika berbeda dari `ANDROID_KEYSTORE_PASSWORD` |

Workflow `.github/workflows/mobile.yml` otomatis memakai secret ini saat dipanggil dari `release.yml` (`sign: true`).

---

## 3. Team Brand Kit Sync (`brand-kit.json`)

Concat mendukung sinkronisasi aset tim terpusat (caption style `caption.toml`, font, logo, dan efek suara/SFX) dari satu file `brand-kit.json`. Secara default aplikasi membaca:

```text
https://raw.githubusercontent.com/rizkyzaneva-sukses/Concat/main/brand-kit.json
```

### Contoh Format `brand-kit.json`

```json
{
  "version": "1.0.0",
  "team_name": "Zaneva Creative",
  "updated_at": "2026-10-05",
  "default_caption_style": "zaneva.bold",
  "accent_color": "#CBF53F",
  "caption_styles": [
    {
      "id": "zaneva.bold",
      "name": "Zaneva Bold Pop",
      "url": "https://cdn.timkamu.com/brand-kit/styles/zaneva-bold.toml",
      "sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
      "filename": "caption.toml"
    }
  ],
  "fonts": [
    {
      "id": "brand-sans-bold",
      "name": "Brand Sans Bold",
      "url": "https://cdn.timkamu.com/brand-kit/fonts/BrandSans-Bold.ttf",
      "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
      "filename": "BrandSans-Bold.ttf"
    }
  ],
  "logos": [
    {
      "id": "logo-white",
      "name": "Logo Putih Transparan",
      "url": "https://cdn.timkamu.com/brand-kit/logos/logo-white.png",
      "filename": "logo-white.png"
    }
  ],
  "sounds": [
    {
      "id": "whoosh-01",
      "name": "Transisi Whoosh",
      "url": "https://cdn.timkamu.com/brand-kit/sounds/whoosh.wav",
      "filename": "whoosh.wav"
    }
  ]
}
```

### Lokasi Instalasi Lokal

- **Caption styles:** `<config>/caption-styles/<id>/caption.toml`
- **Fonts:** `<data>/brand-kit/fonts/<filename>`
- **Logos:** `<data>/brand-kit/logos/<filename>`
- **Sounds:** `<data>/brand-kit/sounds/<filename>`
- **State sinkronisasi:** `<data>/brand-kit/brand-kit-state.json`

### Cara Menghitung SHA-256 (opsional tapi sangat disarankan)

Jika `sha256` diisi, Concat otomatis memverifikasi integritas file dan melewati unduhan ulang apabila file lokal sudah cocok.

**Windows (PowerShell):**
```powershell
(Get-FileHash -Algorithm SHA256 .\BrandSans-Bold.ttf).Hash.ToLower()
```

**macOS / Linux:**
```bash
sha256sum BrandSans-Bold.ttf
```

### Opsi Hosting `brand-kit.json` & Aset

1. **GitHub Repository (paling mudah):**
   - Taruh `brand-kit.json` di root branch `main` repositori `rizkyzaneva-sukses/Concat` dan simpan aset di folder `brand-kit/` lalu referensikan lewat URL `https://raw.githubusercontent.com/...`.
2. **Cloudflare R2 / Amazon S3 + Public Custom Domain:**
   - Upload `brand-kit.json` dan semua folder aset ke bucket R2 dengan domain publik, misalnya `https://assets.timkamu.com/brand-kit.json`.
   - Tidak ada batasan ukuran file atau bandwidth keluar (egress gratis di R2).
3. **Server Internal / Nginx / Caddy:**
   - Sajikan folder statis via HTTPS dan masukkan URL `brand-kit.json` pada pengaturan Brand Kit di aplikasi.

---

## 4. Menjalankan Server Update Sendiri (Custom Update Server)

Jika tim ingin menampung installer & APK di server sendiri (misalnya Cloudflare R2, S3, atau server kantor agar lebih cepat dan bebas rate-limit GitHub API), siapkan struktur statis dengan dua endpoint di bawah satu base URL, misalnya `https://updates.timkamu.com`:

```text
https://updates.timkamu.com/
├── releases.json
└── v0.2.14/
    ├── manifest.json
    ├── Concat-0.2.14-windows-x86_64-setup.exe
    ├── Concat-0.2.14-macos-arm64.dmg
    └── Concat-0.2.14-android-arm64.apk
```

### A. Format `<base>/releases.json`

Menggunakan skema array JSON yang sama dengan GitHub Releases API:

```json
[
  {
    "tag_name": "v0.2.14",
    "published_at": "2026-10-05T10:00:00Z",
    "draft": false,
    "prerelease": false,
    "body": "## Apa yang baru di v0.2.14\n- Auto-update 1-klik dengan tampilan changelog\n- Dukungan Team Brand Kit Sync\n- Perbaikan stabilitas export Android"
  }
]
```

### B. Format `<base>/<tag>/manifest.json`

File ini sama persis dengan `manifest.json` yang dihasilkan oleh `scripts/models.py release-manifest` (cukup ganti `url` tiap paket ke URL server tim Anda):

```json
{
  "schema": 2,
  "product": "Concat",
  "version": "0.2.14",
  "tag": "v0.2.14",
  "binaries": {
    "windows": {
      "x86_64": {
        "setup": {
          "file": "Concat-0.2.14-windows-x86_64-setup.exe",
          "url": "https://updates.timkamu.com/v0.2.14/Concat-0.2.14-windows-x86_64-setup.exe",
          "bytes": 62415872,
          "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        }
      }
    },
    "android": {
      "arm64": {
        "apk": {
          "file": "Concat-0.2.14-android-arm64.apk",
          "url": "https://updates.timkamu.com/v0.2.14/Concat-0.2.14-android-arm64.apk",
          "bytes": 48234496,
          "sha256": "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210"
        }
      }
    }
  }
}
```

### C. Mengaktifkan Custom Update Server di Aplikasi

- **Android:** Buka **Pengaturan → Pembaruan Aplikasi**, isi kolom **Custom Update Server URL** dengan `https://updates.timkamu.com` (tanpa garis miring di akhir), lalu ketuk **Simpan** dan **Cek Update**. Kosongkan lalu ketuk **Simpan** untuk kembali ke GitHub Releases.
- **Desktop:** Set base URL melalui pengaturan server update tim (atau API `concat_host::updates::set_server_url(Some("https://updates.timkamu.com".into()))`).
