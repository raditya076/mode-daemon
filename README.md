# mode-daemon

Daemon **System Tray Windows** berbasis **Rust native** (<1 MB binary, ~0% CPU idle, tanpa Electron/WebView) yang mengatur lingkungan laptop secara otomatis sesuai aktivitas Anda (**Game Mode**, **Focus / Recording Mode**, **Heavy Dev Mode**, dan **Normal Mode**), dilengkapi **Idle Launcher Tamer** untuk menjinakkan launcher game yang lupa ditutup di background.

> **Dokumen ini dirancang untuk dua pembaca sekaligus:**
> 1. **Manusia** — panduan instalasi, pemakaian harian, konfigurasi, dan pemecahan masalah.
> 2. **AI Coding Agent** — lihat bagian [**AI Agent Onboarding Playbook**](#ai-agent-onboarding-playbook) agar AI di laptop baru Anda bisa langsung menginspeksi mesin, membuat `config.toml` yang akurat, mengompilasi, dan memverifikasi semuanya tanpa menebak-nebak.

---

## Daftar Isi

- [Fitur Utama](#fitur-utama)
- [Arsitektur & Cara Kerja](#arsitektur--cara-kerja)
- [Aturan Keamanan & Keandalan](#aturan-keamanan--keandalan)
- [Instalasi & Setup Cepat (Manusia)](#instalasi--setup-cepat-manusia)
- [Panduan Pemakaian System Tray](#panduan-pemakaian-system-tray)
- [AI Agent Onboarding Playbook](#ai-agent-onboarding-playbook)
- [Referensi Lengkap `config.toml`](#referensi-lengkap-configtoml)
- [Referensi CLI](#referensi-cli)
- [Peta Kode & Panduan Ekstensi](#peta-kode--panduan-ekstensi)
- [Troubleshooting & Uninstall](#troubleshooting--uninstall)

---

## Fitur Utama

| Komponen | Kemampuan |
| :--- | :--- |
| **System Tray Native** | Dibangun dengan `tray-icon` + `muda` + Win32 message loop murni (`GetMessageW` — 0% CPU idle, tanpa jendela CMD hitam pada build release). Ikon 4 warna dinamis, menu klik kiri/kanan, single-instance mutex. |
| **Deteksi 3 Lapis (Anti False-Positive)** | **Lapis 1:** Steam `RunningAppID` (+ daftar `steam_ignore_app_ids` untuk utility Steam seperti Wallpaper Engine), launcher langsung (`launchers_direct`), dan pelacakan child-process launcher (`launcher_children`) yang tetap hidup meski launchernya tertutup otomatis. **Lapis 2:** `game_dirs` + `ignore_dirs` + `processes`. **Lapis 3:** fallback opsional Direct3D exclusive fullscreen. |
| **Live Wallpaper Control** | Otomatis pause/resume **Wallpaper Engine** (`-control pause` / `play`) dan **LiteWallpaper** (`--pause` / `--resume`, memeriksa `--status` terlebih dulu agar tidak mengganggu pause manual pengguna). |
| **Windows Power Plan & Power Mode** | Berpindah ke Power Plan klasik (`PowerSetActiveScheme`, mis. `high_performance`) dan **otomatis fallback ke Windows 11 Modern Standby Power Mode Overlay** (`PowerSetActiveOverlayScheme` → *Best Performance*) pada laptop modern yang hanya memiliki 1 Power Plan (`Balanced`), lalu memulihkan persis kondisi sebelumnya. |
| **Laragon Graceful Stop/Start** | Menghentikan service dev yang aktif di bawah `laragon_root` (`mysqld.exe`, `httpd.exe`, `nginx.exe`, `redis-server.exe`) secara aman (`mysqladmin shutdown` → `SendSignalCtrlC`, **tanpa** `TerminateProcess` pada MySQL), lalu menyalakan kembali **hanya** service yang tadinya berjalan. |
| **Windows 11 EcoQoS** | Menerapkan `ProcessPowerThrottling` + prioritas yang bisa dikonfigurasi (`below_normal` default agar voice Discord tetap mulus, atau `idle` untuk daun hijau penuh Task Manager) pada aplikasi background (Chrome, Brave, Discord, VS Code), termasuk tab baru yang muncul selama mode aktif, dan memulihkan prioritas asli saat selesai. |
| **Idle Launcher Tamer** | Menjinakkan launcher yang kelupaan di tray (`steam.exe`, `steamwebhelper.exe`, `HYP.exe`, `EpicGamesLauncher.exe`) setelah idle selama `idle_timeout_mins` dengan mode default `throttle` (EcoQoS). Otomatis menunda jika jendela sedang terbuka **atau** sedang download/update (cek I/O proses + Steam `appmanifest_*.acf`). |
| **Hot-Reload & Crash Recovery** | Menyimpan `config.toml` langsung diterapkan tanpa restart. Semua perubahan aktif dicatat secara atomik di `%LOCALAPPDATA%\mode-daemon\state.json`; jika listrik mati/crash, startup berikutnya otomatis memulihkan state yang tertunda. |

---

## Arsitektur & Cara Kerja

### State Machine Profil (Berbasis Prioritas + Hysteresis)

```mermaid
flowchart LR
    N["Normal Mode (Prioritas 0)"]
    D["heavy_dev (Prioritas 50)\nVirtualBox / Android Studio"]
    F["focus_recording (Prioritas 80)\nOBS / Zoom"]
    G["game (Prioritas 100)\nSteam / Launcher Child / Game Dir"]

    N -->|"Trigger aktif (instan)"| D
    N -->|"Trigger aktif (instan)"| F
    N -->|"Trigger aktif (instan)"| G
    D -->|"Upgrade prioritas (instan)"| F
    D -->|"Upgrade prioritas (instan)"| G
    F -->|"Upgrade prioritas (instan)"| G
    G -->|"Trigger berhenti + cooldown 20 dtk"| N
    F -->|"Trigger berhenti + cooldown 20 dtk"| N
    D -->|"Trigger berhenti + cooldown 20 dtk"| N
```

- **Upgrade instan:** Pindah dari `Normal` ke profil mana pun, atau dari profil prioritas rendah ke tinggi, langsung terjadi tanpa jeda.
- **Downgrade dengan Hysteresis (`revert_cooldown_secs`):** Menunggu mis. 20 detik sebelum turun prioritas / kembali ke `Normal` agar tidak *flapping* saat Alt-Tab atau transisi launcher → game.
- **Reconciliation berbasis diff (Idempoten):** Pindah dari `heavy_dev` (wallpaper pause) ke `game` (wallpaper pause + Power Plan + Laragon + EcoQoS) **tidak** mem-play lalu mem-pause wallpaper ulang; hanya selisih aksinya yang diterapkan.

### Urutan Pencarian `config.toml`
Saat `mode-daemon.exe` dijalankan, file konfigurasi dicari berurutan:
1. Path eksplisit dari flag `--config <PATH>`
2. `./config.toml` di *current working directory*
3. `<folder_exe>/config.toml` (sebelah `mode-daemon.exe`)
4. `<repo_root>/config.toml` (khusus bila dijalankan langsung dari `target\release\` atau `target\debug\`)
5. `%LOCALAPPDATA%\mode-daemon\config.toml` (dibuat otomatis dari template `config.example.toml` jika belum ada)

File `config.toml` di-gitignore agar path & password mesin lokal Anda tidak pernah ikut ter-upload ke GitHub. Selalu salin dari `config.example.toml` di tiap laptop.

---

## Aturan Keamanan & Keandalan

Siapa pun (manusia atau AI) yang mengembangkan repo ini wajib menjaga 5 invarian berikut:

1. **Anti-Cheat Safe (Read-Only terhadap Game):** Proses game hanya dibaca metadatanya (`CreateToolhelp32Snapshot`, `QueryFullProcessImageNameW`, Registry Steam). **Jangan pernah** inject DLL, membaca memori proses game, atau mengubah prioritas proses game.
2. **Database Safety (No Force-Kill MySQL):** `mysqld.exe` / `mariadbd.exe` hanya dihentikan lewat `mysqladmin.exe shutdown` lalu fallback `SendSignalCtrlC`. Jika gagal berhenti dalam timeout, biarkan tetap hidup daripada merusak data InnoDB.
3. **Snapshot & Safe Restore:** Jangan pernah menyalakan kembali service, memulihkan Power Plan, atau me-resume wallpaper yang sejak awal memang sudah mati/dijeda oleh pengguna.
4. **Anti PID-Reuse:** Setiap PID yang masuk EcoQoS/Tamer disimpan bersama `creation_time_100ns` (`GetProcessTimes`). Saat revert/crash recovery, PID diverifikasi waktu pembuatannya terlebih dulu sebelum disentuh.
5. **Atomic Persistence:** `state.json` ditulis ke `state.json.tmp` → `sync_all()` → `MoveFileExW(MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)`.

---

## Instalasi & Setup Cepat (Manusia)

### 1. Prasyarat di Laptop Windows Baru
- **OS:** Windows 10 / Windows 11 (x64)
- **Visual Studio Build Tools 2022+** dengan workload **Desktop development with C++** (menyediakan linker `link.exe` MSVC dan Windows SDK).
- **Rust Toolchain (`rustup`):** unduh dari [rustup.rs](https://rustup.rs). File [rust-toolchain.toml](rust-toolchain.toml) otomatis memilih `stable-x86_64-pc-windows-msvc` agar tidak bentrok jika MinGW juga terpasang.

### 2. Clone, Konfigurasi, dan Build
Buka **PowerShell / Windows Terminal**:

```powershell
# 1. Clone repo ke lokasi tanpa spasi (disarankan Drive D atau C:\dev)
git clone <URL_REPO_GITHUB_ANDA> mode-daemon
cd mode-daemon

# 2. Buat config lokal dari template
Copy-Item config.example.toml config.toml
notepad config.toml   # Sesuaikan path, folder game, dan preferensi laptop ini

# 3. Jalankan unit test untuk memastikan semua berjalan normal
cargo test

# 4. Kompilasi binary release (ukurannya ~0.85 MB, tanpa jendela CMD hitam)
cargo build --release
```

### 3. Verifikasi & Jalankan
```powershell
# A. Cek validitas config.toml dan path aplikasi yang terdeteksi
.\target\release\mode-daemon.exe --check-config | Out-Host

# B. Cek kondisi live PC saat ini (read-only, tidak mengubah apa pun)
.\target\release\mode-daemon.exe --status | Out-Host

# C. Simulasi live dengan log di terminal tanpa mengubah sistem (opsional)
.\target\release\mode-daemon.exe --console --dry-run

# D. Jalankan harian langsung di System Tray (tanpa jendela hitam)
.\target\release\mode-daemon.exe
```

> **Catatan:** Menjalankan `mode-daemon.exe` hanya aktif untuk sesi Windows saat ini (akan mati saat keluar lewat `Exit & Restore All` atau saat Shutdown/Restart). Jika ingin otomatis menyala tiap laptop hidup, centang **`Start with Windows`** di menu System Tray (atau jalankan `--install-autostart`).

---

## Panduan Pemakaian System Tray

### Arti 4 Warna Ikon Bulat
| Warna Ikon | Status |
| :--- | :--- |
| **Hijau (Emerald)** | **Normal Mode** — sistem berjalan seperti biasa. |
| **Merah / Oranye** | **Game Mode** — aksi game aktif (wallpaper pause, Power Plan, Laragon stop, EcoQoS). |
| **Biru / Indigo** | **Focus / Recording** atau **Heavy Dev Mode** — wallpaper pause, Laragon tetap jalan. |
| **Abu-abu (`\|\|`)** | **Pause Automation** — deteksi otomatis dijeda di Normal Mode. |

### Menu Klik Kiri / Klik Kanan
- **`Status: ...`** & **`Active: ...`**: info live mode aktif, alasan pemicu, dan aksi yang sedang berlaku.
- **`Mode: Auto (Smart Detect)`**: mode otomatis standar.
- **`Pause Automation (Normal)`**: jeda otomatisasi sementara dan pulihkan semua aksi.
- **`Force Profile` → `Force <nama>`**: paksa aktifkan profil tertentu secara manual (berguna untuk mengetes efek langsung tanpa membuka game).
- **`Reload config.toml`**: paksa muat ulang konfigurasi (sebenarnya sudah otomatis saat file disimpan).
- **`Open config.toml`**: buka file konfigurasi yang sedang aktif dipakai daemon.
- **`Open Log File`**: buka log runtime di `%LOCALAPPDATA%\mode-daemon\mode-daemon.log`.
- **`Start with Windows`**: aktifkan/matikan autostart lewat `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\ModeDaemon`.
- **`Exit & Restore All`**: pulihkan seluruh perubahan (wallpaper, Power Plan, Laragon, EcoQoS, Tamer) lalu keluar bersih.

---

## AI Agent Onboarding Playbook

> **Cara memakai bagian ini di laptop baru:**  
> Clone repo ini di laptop baru Anda, buka dengan AI coding assistant (Antigravity, Claude Code, Codex, Cursor, dll.), lalu kirim prompt ini:
>
> ```text
> Baca README.md di repo ini, jalankan prosedur di bagian "AI Agent Onboarding Playbook"
> untuk menginspeksi laptop ini, buatkan config.toml yang cocok dengan game, launcher,
> wallpaper, power plan, dan dev server di laptop ini, lalu build release dan verifikasi
> dengan cargo test, --check-config, serta --status.
> ```

### Step 1 — Machine Discovery (Read-Only PowerShell Inspection)
AI agent MUST run read-only discovery on the target laptop **before** writing `config.toml`. Do **not** hardcode paths from another machine.

```powershell
# 1. Power Plans (identify OEM plans like ASUS Recommended / Lenovo / Balanced / High performance)
Write-Output '=== POWER PLANS ==='
powercfg /list

# 2. Rust & MSVC Toolchain check
Write-Output '=== TOOLCHAIN ==='
rustc --version; cargo --version; rustup toolchain list

# 3. Steam Libraries & Installed AppIDs (spot non-game Steam utilities to put in steam_ignore_app_ids!)
Write-Output '=== STEAM ==='
$steamPath = (Get-ItemProperty 'HKCU:\Software\Valve\Steam' -ErrorAction SilentlyContinue).SteamPath
Write-Output "SteamPath=$steamPath"
$libDirs = @()
if ($steamPath) {
    $vdf = Join-Path $steamPath 'steamapps\libraryfolders.vdf'
    if (Test-Path $vdf) {
        $libDirs = [regex]::Matches((Get-Content $vdf -Raw), '"path"\s+"([^"]+)"') |
            ForEach-Object { $_.Groups[1].Value -replace '\\\\', '\' }
    }
    if (-not $libDirs) { $libDirs = @($steamPath) }
}
foreach ($lib in $libDirs) {
    Write-Output "Library: $lib"
    Get-ChildItem (Join-Path $lib 'steamapps\appmanifest_*.acf') -ErrorAction SilentlyContinue | ForEach-Object {
        $c = Get-Content $_.FullName -Raw
        $id = ([regex]::Match($c, '"appid"\s+"(\d+)"')).Groups[1].Value
        $name = ([regex]::Match($c, '"name"\s+"([^"]+)"')).Groups[1].Value
        Write-Output "  AppID=$id | $name"
    }
}

# 4. Wallpaper Apps (Wallpaper Engine, LiteWallpaper, Lively)
Write-Output '=== WALLPAPER APPS ==='
foreach ($p in @(
    "$env:LOCALAPPDATA\Programs\LiteWallpaper\LiteWallpaper.Runtime.exe",
    "C:\Program Files (x86)\Steam\steamapps\common\wallpaper_engine\wallpaper64.exe",
    "D:\Steam\steamapps\common\wallpaper_engine\wallpaper64.exe"
)) { if (Test-Path $p) { Write-Output "Found: $p" } }
foreach ($lib in $libDirs) {
    $we = Join-Path $lib 'steamapps\common\wallpaper_engine\wallpaper64.exe'
    if (Test-Path $we) { Write-Output "Found: $we" }
}

# 5. Local Dev Stacks (Laragon / XAMPP)
Write-Output '=== DEV STACKS ==='
foreach ($d in @('C:\laragon','D:\laragon','C:\xampp','D:\xampp')) {
    if (Test-Path $d) { Write-Output "Found: $d" }
}

# 6. Common Game Drives, Launchers & Installed Apps
Write-Output '=== DRIVES & COMMON GAME FOLDERS ==='
Get-PSDrive -PSProvider FileSystem | Where-Object { $_.Used -gt 0 } | ForEach-Object {
    $root = $_.Root
    Get-ChildItem $root -Directory -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -match 'game|steam|epic|hoyo|yostar|riot|blizzard|ubisoft|ea|xbox|ldplayer|bluestacks|emulator|obs|android|virtualbox' } |
        Select-Object -ExpandProperty FullName
}

# 7. Installed Browsers / Chat / Dev Tools (candidates for EcoQoS & Focus/Heavy Dev triggers)
Write-Output '=== STARTUP & RUNNING APPS ==='
Get-Process -ErrorAction SilentlyContinue |
    Where-Object { $_.MainWindowTitle -ne '' } |
    Select-Object ProcessName, Path | Sort-Object ProcessName -Unique | Format-Table -AutoSize
```

### Step 2 — Decision Checklist When Generating `config.toml`
Copy `config.example.toml` to `config.toml` and tailor each section using Step 1 findings:

1. **`[paths]`**
   - Set `wallpaper_engine_exe`, `lite_wallpaper_runtime_exe`, `laragon_root`, and `steam_dir` to the exact verified paths found in Step 1 (or omit keys for apps not installed on this laptop).
2. **`[profiles.triggers]` for `game`**
   - **Steam utility exclusion (`steam_ignore_app_ids`):** Inspect every `AppID` listed in Step 1. Add ANY non-game Steam utility/overlay/widget to `steam_ignore_app_ids` so running it via Steam never triggers Game Mode. Common examples:
     - `431960` — Wallpaper Engine
     - `3678970` — TBH: Task Bar Hero
     - `993090` — Lossless Scaling
     - `629520` — Soundpad
     - `1366800` — Crosshair X
   - **Launcher children (`launcher_children`):** Include only launchers installed on this laptop (`HYP.exe`, `EpicGamesLauncher.exe`, `RiotClientServices.exe`, `Battle.net.exe`, `EADesktop.exe`, `upc.exe`, `SilverPalaceLauncherGlobal.exe`, etc.).
   - **Standalone game folders (`game_dirs`):** Add folders containing standalone/non-Steam games (e.g., `D:\Games`, `D:\YostarGames\Arknights_EN`).
   - **CRITICAL — Anti-False-Positive Check (`ignore_dirs` & `ignore_processes`):**
     - Check whether ANY launcher itself is installed *inside* one of `game_dirs` (for example, `D:\Game\Epic Game\Epic Games\Launcher` or `D:\YostarGames\Arknights_EN_Gamelauncher`).
     - If so, either narrow `game_dirs` to the game subfolder OR add the launcher directory to `ignore_dirs` and its `.exe` + web helper binaries to `ignore_processes`.
   - **Direct launchers (`launchers_direct`):** Only add emulators opened exclusively to play (e.g. `dnplayer.exe` for LDPlayer, `HD-Player.exe` for BlueStacks). Never put Steam/Epic/HoYoPlay here.
   - **Universal fallback:** Keep `detect_d3d_fullscreen = false` by default (avoids false positives on fullscreen video/apps); set `true` only if the user asks for coverage of unlisted fullscreen games.
3. **`[profiles.actions]`**
   - **`power_plan` & `power_mode`:** Pick a plan from `powercfg /list` (e.g. `"high_performance"` or an OEM performance plan name/GUID). On Modern Standby Windows 11 laptops that only expose `Balanced`, keeping `power_plan = "high_performance"` (or setting `power_mode = "best_performance"`) **automatically switches the Windows Power Mode slider (`PowerSetActiveOverlayScheme`)** to *Best Performance* and restores the prior Power Mode on revert! Verify with `mode-daemon.exe --status` (`Power Mode` line).
   - **`stop_laragon`:** Set `true` only if Laragon is installed; set `false` otherwise. If MySQL has a non-empty root password, set `mysql_password` in `[laragon]` (and keep `config.toml` gitignored!).
   - **`throttle_processes`:** Match the user's actual browsers/chat/IDE executables (`chrome.exe`, `brave.exe`, `msedge.exe`, `firefox.exe`, `Discord.exe`, `Code.exe`, etc.).
4. **`[eco_qos]` & `[idle_launcher_tamer]`**
   - Default `eco_qos.priority = "below_normal"` (safe for Discord voice); switch to `"idle"` only if user wants Task Manager's strict green-leaf Efficiency Mode badge.
   - Default `idle_launcher_tamer.mode = "throttle"` (safe, instant resume); switch to `"auto_shutdown"` only if user prefers freeing RAM by shutting down idle Steam (`steam.exe -shutdown`).
5. **Confirm with user if uncertain:** Ask the user if there are additional games on another drive, extra profiles wanted (e.g. `streaming`, `study`), or non-Laragon dev servers (XAMPP/Docker/PostgreSQL — see [Extension Guide](#peta-kode--panduan-ekstensi)).

### Step 3 — Build & Verification Protocol (Mandatory Before Declaring Done)
Run these exact commands and verify real output:

```powershell
# 1. All unit + live Win32 kernel tests must pass (0 failures)
cargo test

# 2. Release build must succeed cleanly (0 warnings)
cargo build --release

# 3. Validate generated config.toml and confirm all resolved paths exist
Start-Process -FilePath '.\target\release\mode-daemon.exe' -ArgumentList '--check-config' -NoNewWindow -Wait

# 4. Verify live detection, active power plan, and Steam RunningAppID reading
Start-Process -FilePath '.\target\release\mode-daemon.exe' -ArgumentList '--status' -NoNewWindow -Wait
```

---

## Referensi Lengkap `config.toml`

### `[general]`
| Key | Tipe | Default | Keterangan |
| :--- | :--- | :--- | :--- |
| `poll_interval_ms` | `u64` | `2000` | Interval scan proses & cek hot-reload (di-clamp `500..=30000` ms). |
| `revert_cooldown_secs` | `u64` | `20` | Waktu tunggu hysteresis sebelum turun prioritas / kembali ke Normal Mode. |
| `log_level` | `string` | `"info"` | Level log: `"off"`, `"error"`, `"warn"`, `"info"`, `"debug"`, `"trace"`. |

### `[paths]`
| Key | Tipe | Default | Keterangan |
| :--- | :--- | :--- | :--- |
| `wallpaper_engine_exe` | `path?` | auto-detect | Path ke `wallpaper64.exe` / `wallpaper32.exe`. |
| `lite_wallpaper_runtime_exe` | `path?` | auto-detect | Path ke `LiteWallpaper.Runtime.exe`. |
| `laragon_root` | `path?` | auto-detect (`D:\laragon`, `C:\laragon`) | Root instalasi Laragon; hanya proses dari dalam folder ini yang disentuh. |
| `steam_dir` | `path?` | auto-detect (`HKCU\...\SteamPath`) | Root Steam untuk memeriksa `appmanifest_*.acf` (proteksi download tamer). |

### `[laragon]`
| Key | Tipe | Default | Keterangan |
| :--- | :--- | :--- | :--- |
| `mysql_user` | `string` | `"root"` | User untuk `mysqladmin.exe shutdown`. |
| `mysql_password` | `string?` | none | Password root MySQL jika ada. |
| `mysql_port` | `u16?` | none | Port MySQL jika non-default (`3306`). |
| `graceful_timeout_secs` | `u64` | `10` | Timeout tunggu graceful exit per service (di-clamp `2..=60` detik). |
| `services` | `string[]` | `["mysqld.exe", "httpd.exe", "nginx.exe", "redis-server.exe"]` | Daftar binary service Laragon yang boleh dikelola. |

### `[eco_qos]`
| Key | Tipe | Default | Keterangan |
| :--- | :--- | :--- | :--- |
| `priority` | `enum` | `"below_normal"` | `"below_normal"` (aman untuk voice Discord), `"idle"` (daun hijau penuh Task Manager), atau `"keep"` (EcoQoS tanpa ubah priority class). |

### `[idle_launcher_tamer]`
| Key | Tipe | Default | Keterangan |
| :--- | :--- | :--- | :--- |
| `enabled` | `bool` | `true` | Aktifkan/matikan Idle Launcher Tamer. |
| `idle_timeout_mins` | `u64` | `20` | Durasi launcher tersembunyi/minimized tanpa download sebelum dijinakkan. |
| `mode` | `enum` | `"throttle"` | `"off"`, `"throttle"` (EcoQoS, paling aman), atau `"auto_shutdown"` (`steam.exe -shutdown` untuk Steam, fallback EcoQoS untuk launcher lain). |
| `targets` | `string[]` | `["steam.exe", "steamwebhelper.exe", "HYP.exe", "EpicGamesLauncher.exe"]` | Proses launcher yang dipantau. Dikelompokkan otomatis per keluarga (`steam`, `epic`, `hoyoplay`). |
| `io_activity_threshold_bytes_per_sec` | `u64` | `65536` | Ambang I/O (64 KB/s) — di atas ini dianggap sedang download/update. |

### `[[profiles]]`
| Key | Tipe | Keterangan |
| :--- | :--- | :--- |
| `name` | `string` | Nama unik profil (tidak boleh kosong atau `"normal"`). |
| `priority` | `u32` | Prioritas lebih tinggi menang bila beberapa trigger aktif bersamaan. |

#### `[profiles.triggers]`
| Key | Tipe | Keterangan |
| :--- | :--- | :--- |
| `steam_running_game` | `bool` | Cek `HKCU\Software\Valve\Steam\RunningAppID > 0`. |
| `steam_ignore_app_ids` | `u32[]` | Steam AppID yang diabaikan (utility non-game seperti `431960` Wallpaper Engine). |
| `launchers_direct` | `string[]` | Proses emulator/launcher yang langsung memicu profil saat berjalan. |
| `launcher_children` | `string[]` | Launcher yang baru memicu profil saat melahirkan child process non-ignored (PID anak tetap dilacak meski launcher keluar). |
| `game_dirs` | `string[]` | Folder game; `.exe` non-ignored apa pun di dalamnya memicu profil. |
| `ignore_dirs` | `string[]` | Sub-folder di dalam `game_dirs` yang dikecualikan (mis. folder launcher). |
| `processes` | `string[]` | Nama `.exe` eksplisit (case-insensitive). |
| `ignore_processes` | `string[]` | Helper/browser/crash-handler yang selalu diabaikan. |
| `detect_d3d_fullscreen` | `bool` | Fallback deteksi `QUNS_RUNNING_D3D_FULL_SCREEN`. |
| `fullscreen_ignore_processes` | `string[]` | Aplikasi yang diabaikan saat fallback fullscreen aktif (browser, VLC, PowerPoint, Explorer). |

#### `[profiles.actions]`
| Key | Tipe | Keterangan |
| :--- | :--- | :--- |
| `pause_wallpaper_engine` | `bool` | Pause/resume Wallpaper Engine jika sedang berjalan. |
| `pause_lite_wallpaper` | `bool` | Pause/resume LiteWallpaper jika aktif dan tidak di-pause manual. |
| `power_plan` | `string?` | Alias (`"high_performance"`, `"balanced"`, `"power_saver"`), nama Power Plan OEM (mis. `"asus_recommended"`), atau GUID mentah. Otomatis fallback ke Power Mode Overlay pada laptop Modern Standby yang hanya punya `Balanced`. |
| `power_mode` | `string?` | Opsional: kontrol langsung slider Power Mode Windows 10/11 (`"best_performance"`, `"balanced"`, `"best_power_efficiency"`, atau GUID overlay). |
| `stop_laragon` | `bool` | Graceful stop & safe restart service Laragon yang sedang berjalan. |
| `throttle_processes` | `string[]` | Daftar proses background yang diturunkan ke EcoQoS saat profil aktif. |

---

## Referensi CLI

```text
mode-daemon.exe [OPTIONS]
```

| Flag | Fungsi |
| :--- | :--- |
| *(tanpa flag)* | Jalankan daemon langsung di System Tray tanpa jendela konsol. |
| `-c, --config <PATH>` | Gunakan file `config.toml` tertentu. |
| `--console` | Tampilkan log live di terminal sambil menjalankan System Tray. |
| `--dry-run` | Simulasikan deteksi & perpindahan mode tanpa mengubah state sistem nyata. |
| `--status` | Cetak diagnostik live (Power Plan, Steam `RunningAppID`, deteksi mode, `state.json`) lalu keluar. |
| `--check-config` | Validasi `config.toml` dan cetak semua path/profil yang terdeteksi lalu keluar. |
| `--revert` | Jalankan pemulihan crash recovery dari `state.json` secara manual lalu keluar. |
| `--install-autostart` | Daftarkan `mode-daemon` ke `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`. |
| `--uninstall-autostart` | Hapus `mode-daemon` dari Windows Run startup. |
| `-h, --help` | Tampilkan bantuan CLI. |

---

## Peta Kode & Panduan Ekstensi

```text
mode-daemon/
├── Cargo.toml                 # Dependencies (pure Win32 + tray-icon + muda + serde/toml)
├── rust-toolchain.toml        # Pin MSVC toolchain (stable-x86_64-pc-windows-msvc)
├── config.example.toml        # Template konfigurasi portabel (aman untuk Git)
├── config.toml                # Konfigurasi lokal mesin ini (di-gitignore)
└── src/
    ├── main.rs                # CLI args, single-instance guard, startup entry
    ├── config.rs              # Schema TOML, validasi, path auto-detect, mtime hot-reload
    ├── state.rs               # PersistedState & atomic MoveFileExW state.json store
    ├── logging.rs             # File logger 2 MiB rotating + optional stderr
    ├── win32.rs               # Wrapper Win32 aman (Toolhelp32, Power, EcoQoS, Registry, Window, Subprocess)
    ├── detector.rs            # Detektor 3 lapis + pelacakan child PID + cache path per PID
    ├── engine.rs              # ProfileEngine<E: ActionExecutor>, prioritas, hysteresis, crash recovery
    ├── tray.rs                # Ikon RGBA 32x32 dinamis, menu muda, event loop GetMessageW
    └── actions/
        ├── mod.rs             # Trait ActionExecutor & LiveActionExecutor
        ├── wallpaper.rs       # Kontrol Wallpaper Engine & LiteWallpaper
        ├── power.rs           # Switch & restore Windows Power Plan
        ├── laragon.rs         # Graceful stop & exact restart MySQL/Apache/Nginx/Redis
        ├── eco_qos.rs         # Incremental apply & PID-safe revert EcoQoS
        └── tamer.rs           # Idle Launcher Tamer (visibility + I/O + Steam ACF download guard)
```

### Cara Menambah Aksi Baru (Untuk Developer & AI Agent)
Misalnya Anda ingin menambah dukungan **XAMPP**, **Lively Wallpaper**, **Windows Focus Assist (DND)**, atau **Monitor Refresh Rate**:
1. Tambahkan field konfigurasi di `ProfileActions` ([src/config.rs](src/config.rs)) dengan `#[serde(default)]` agar tetap kompatibel dengan `config.toml` lama.
2. Tambahkan revert token di `PersistedState` ([src/state.rs](src/state.rs)) dan perbarui `PersistedState::has_pending_reverts()`.
3. Buat modul baru `src/actions/<aksi_baru>.rs` dengan fungsi idempoten `pub fn reconcile(..., state: &mut PersistedState, dry_run: bool) -> bool` (bandingkan kondisi sekarang vs target; jangan pernah override snapshot awal bila sudah tersimpan).
4. Daftarkan modul di [src/actions/mod.rs](src/actions/mod.rs) dan panggil `reconcile` di dalam `LiveActionExecutor::reconcile_profile` (otomatis ikut dipulihkan oleh `revert_all` saat exit & crash recovery).
5. Tambahkan unit test dan jalankan `cargo test` + `cargo build --release`.

---

## Troubleshooting & Uninstall

### 1. Error `dlltool.exe` / `{Illegal System DLL Relocation}` saat build
Terjadi jika `rustup` memakai toolchain `x86_64-pc-windows-gnu` (MinGW). Pastikan [rust-toolchain.toml](rust-toolchain.toml) tetap ada dan **Visual Studio Build Tools (C++ workload)** sudah terpasang. Jika `stable-x86_64-pc-windows-msvc` belum terinstal:
```powershell
rustup toolchain install stable-x86_64-pc-windows-msvc
```

### 2. Error `Access is denied (os error 5)` saat `cargo build --release`
`mode-daemon.exe` sedang berjalan di System Tray sehingga file `.exe` dikunci oleh Windows. Klik ikon di System Tray → **`Exit & Restore All`**, lalu jalankan `cargo build --release` lagi.

### 3. Game tidak memicu Game Mode (atau Launcher malah memicu Game Mode)
1. Buka game atau launcher yang ingin dicek.
2. Jalankan `.\target\release\mode-daemon.exe --status | Out-Host` atau `.\target\release\mode-daemon.exe --console --dry-run`.
3. Periksa nama `.exe` dan path-nya di Task Manager / Process Explorer, lalu sesuaikan `game_dirs`, `ignore_dirs`, `ignore_processes`, atau `steam_ignore_app_ids` di `config.toml` (klik **`Open config.toml`** dari tray).

### 4. Uninstall Bersih (Tanpa Sisa)
1. Klik ikon tray → hilangkan centang **`Start with Windows`** (atau jalankan `mode-daemon.exe --uninstall-autostart`).
2. Klik **`Exit & Restore All`**.
3. Hapus folder project dan (opsional) folder log/state di `%LOCALAPPDATA%\mode-daemon`. Tidak ada Windows Service atau driver yang terpasang.
