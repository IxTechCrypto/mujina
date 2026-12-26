# Changelog

## v6.1.0 (Planned Roadmap)
- **1-Click GitHub OTA Updates (`/firmware`):** Check latest `IxTechCrypto/mujina` GitHub release directly from the dashboard, display changelog, verify SHA-256 (with optional signature verification), and apply updates with one click.
- **Per-Chip Spatial Split Mining & Daily Pool Schedules:** Optional chip-partitioned multi-pool mode (assigning subsets of the 12 ASICs directly to separate pools simultaneously alongside existing 60 s time-slicing) plus local time-of-day scheduled pool switching.
- **Custom LCD Photo Wallpaper & 1-Click Dark Mode:** Upload and center-crop custom JPEG/PNG/WebP wallpaper photos onto the 240×240 round LCD, plus a 1-click Dark Mode toggle to black out both LCD and front WS2812 LEDs.

## v6.0.0 (2026-12-25)
- **Tactile Soft-UI Minimal Theme (Web + Nano 3S Circular LCD):** Redesigned the Minimal theme across all six web pages (`dashboard`, `info`, `led`, `firmware`, `pool`, `tuning`), the ESP32 gzipped bundle (`dashboard.html.gz`, reduced from `95.9 KB` to `66.9 KB`), and the 240×240 circular LCD (`nano3s_ui`) to a matte off-white (`#e7ebea`) sculpted neumorphic surface with safety orange (`#f05223`) highlights, charcoal ink (`#1b1f23`), and crisp active navigation pills.
- **`/info` Responsiveness, Header Consistency & Clock Zones Toggle:** Made external font stylesheets non-render-blocking across all pages, parallelized `/api/v0/system` + `/nano3s-detail` on `/info`, removed `text-transform: uppercase` from subpage `h1` headers so `//ixOS` casing and `26px` sizing stay uniform, added a **Show Clock Zones on Dashboard** toggle in `/info` (off by default, saved in `localStorage`), and added a headless Chrome E2E UI/UX test suite (`scripts/test_ui_e2e.py`, `just ui-e2e`).
- **Aggressive PD / PSU Override Power Target Fix:** Changed the Nano 3S manual PSU override safety trip from `override * 1.03` to `override + 5 W` (still clamped to `40..=150 W` / `40..=165 W` at `≥ 26 V`). Fixes **Aggressive PD (130 W)** capping Live Tuning power targets at `128.9 W` (now `130.0 W` max, trip `135.0 W`) so **HIGH mode (130 W)** applies directly without switching to `Custom`.
- **Per-Chip Offset Reset Fix:** Added a dirty flag (`CHIP_OFFSETS_DIRTY`) to prevent background telemetry polling from overwriting unsaved per-chip MHz offset edits or **Reset to 0** clicks before **Apply Chip Offsets** is pressed.
- **`/info` Chip Health Overhaul:** Decoupled `chipHealth()` from PLL clock-zone distribution so healthy chips are no longer flagged red/amber based on zone spread; now scores on hashrate (`<1 GH/s` or `<60%`/`<80%` median), `spd_dh` (`>10%`/`>20%`), and temp (`>86 °C`/`>=92 °C`). Renamed `"Engines at full speed"` to `"Clock zones"` (`Z1–Z4`, sorted by `zoneScore`) and updated tooltips.
- **Chip Temp Bands & 4-Stage Clock-Zone Bars:** Aligned Nano 3S chip temperature bands to `<75 °C / 75–85 °C (Best) / 85–90 °C / >90 °C`, added a compact 4th `.chip-zone-row` stacked bar with `a/b/c/d` counts and `Z1–Z4` legend on `/dashboard` chip cards (toggled via `/info`, off by default), and widened `.ov-zone-cell` on `/info` mobile cards.

## v6.0.0-rc1 (2026-12-19)
- **Persistent Fan & Tuning Settings:** Manual fan duty now persists across both UI refreshes and full miner reboots (with automatic 90 °C thermal override when AutoTune is off, and automatic return to Auto when setting a chip temperature target). Saved Live Tuning settings also reload cleanly on page refresh.
- **INFO Tab Overhaul:** Streamlined Overview with a collapsible Advanced Diagnostics drawer, A3197S per-chip health summaries, click-to-expand chip details, and stable tooltips across live 2 s refreshes.
- **Manual Tuning & Power Clarity:** Added an Advanced Manual Tuning drawer, Power Limits info box, live Input Power labels, 26 mV voltage grid enforcement with clear validation errors, and dynamic PSU ceiling bounds.
- **Mining Celebration Sounds:** Wired `high_diff` (new best share) and `block_found` buzzer alerts with a persisted toggle, removed the broken `voodoo_people` tile, and standardized Sounds UI cards.
- **Dashboard Polish:** Added live Fan/Power bars, Pool role badges, 2-tap confirmation for destructive actions, theme swatches, UI contract checks (`scripts/test_ui_contracts.py`), and synced the ESP32 `dashboard.html.gz` bundle.

## v6.0.0-beta1 (2026-12-14) — ixOS Rebrand
- **Stratum V2 Extended-Channel Multi-Pool Support (`IxTechCrypto/mujina#4`, `karpuzmining`, `256foundation/mujina` #65 & #125):**
  - Added Noise_NX encrypted, authority-key-authenticated Stratum V2 (`stratum2+tcp://host:port/<authority_key>`) alongside Stratum V1 in the live multi-pool scheduler, with Base58Check validation on `PUT /api/v0/pools`, NTP clock-sync floor, `[SV2]` dashboard/pool badges, and protocol-neutral extranonce handling.
- **Canaan A3197S V/F Sequencing Fix (`IxTechCrypto/mujina#5`, `karpuzmining`):**
  - Fixed V/F ramp ordering in both Core 1 (`rtos_core/src/main.c`) and Core 0 (`mujina-miner/src/board/nano3s.rs`) so core-rail voltage raises always precede PLL clock increases and clock decreases always precede rail drops (correcting the premature `v5.3.0` note).
- **ixOS Distribution Rebrand (`256foundation/mujina#150` Alignment):**
  - Rebranded IxTech's Mujina-based home miner firmware distribution as **ixOS** (`v6.0.0`), keeping `mujina-minerd` under the hood with full 256 Foundation and `aadhi1014/nano-mujina` attribution.
  - Updated `mujina-miner` (`Cargo.toml`, `/api/v0/system` `distribution: "ixOS"`), `dashboard.html` and all embedded web pages (`firmware`, `info`, `led`, `pool`, `tuning`), `nano3s_ui` LCD header, and `build_v5_release.py` (`ixos-nano3s-v6.0.0-*` artifacts).
  - Preserved canonical `/api/v0/*` REST contract, `mujina-minerd` / `MJBUNDL1` OTA compatibility, and `localStorage` keys for zero-breakage v5 → v6 upgrades.

## v5.3.1 (2026-12-13)
- **IxTech-First Circular LCD Boot & Button Cycle (`deploy/mujina_display_startup.sh`, `nano3s_ui/c_driver/driver.c`, `fb_hijack/src/fb_button.rs`, `nano3s.rs`)**:
  - Updated the Avalon Nano 3S 240×240 circular LCD to boot directly onto the animated `ixlogo` (`ixtech.xyz`) screen and placed `ixlogo` first in the front-panel button cycle (`ixlogo` → `mujina-logo` → `nano3s` → `nano3s-tuner` → `ip` → `[parasite-logo]` → `plasma` → `ixlogo`).
- **IxTech Pool Factory Default & Empty-Worker Guard (`build_v5_release.py`, `deploy/mujina_display_startup.sh`, `mujina-esp32/src/net_web.rs`, `dashboard.html`, `pool.html`)**:
  - Set `IxTech Pool` (`stratum+tcp://ixtech-pool.xyz:3456`) as the out-of-the-box factory default pool across Nano 3S sanitized release configs, startup fallback, `+ ADD POOL` presets, and `mujina-esp32` embedded builds.
  - Added client-side validation in `dashboard.html` and `/pool` rejecting pool saves with an empty worker/wallet address.
- **IxTech Web Flasher & Ecosystem Branding (`dashboard.html`, `pool.html`, `info.html`, `led.html`, `tuning.html`, `firmware.html`, `README.md`)**:
  - Added `BY IXTECH` badges and footer navigation links to `https://ixtech.xyz/`, `https://flash.ixtech.xyz/`, and `https://stats.ixtech-pool.xyz/`.

## v5.3.0 (2026-12-12)
- **MaxHash Envelope, `160 W` High-Voltage Unlock, Power-Capped V/F Trade & Auto Stage 2 Per-Chip (`nano3s_auto_tune.rs`, `nano3s_tuner_core.rs`, `nano3s.rs`, `dashboard.html`)**:
  - Raised `MaxHash` default fan target to `92 °C` (`94 °C` thermal cap), unlocked up to `160 W` PSU ceiling when input bus voltage is `>= 26 V` (with `> 140 W` UI warning), and added ITD-guarded, loop-free power-capped V/F trade.
  - Defaulted Stage 2 `ChipTuner` (`chip_tune`) to `on` on profile/target switches (while zeroing old offsets to `[0; 12]`), matching the dashboard UI.
- **Self-Healing `/mntapp` OTA & `ipc6.log` Cap (`nano3s.rs`, `mujina_display_startup.sh`, `rtos_core/src/main.c`)**:
  - Reclaims `/mntapp` UBIFS space (in-place `ipc6.log` truncation `> 512 KiB`, legacy flash log cleanup while preserving the `/sharefs/biglog` symlink) before staging companion binaries so existing field units do not hit split-brain `ENOSPC` upgrades.
  - Removed broken K230 `sharefs` `ftruncate()` spam in `rtos_core` and added Linux-side in-place `> 1 MiB` `ipc6.log` truncation at boot and in the 5-minute log watchdog.
- **Live Multi-Pool Hashrate Allocation (`pool_config`, `pool_alloc`, `pool_director`, `scheduler`, `api/v0.rs`, `dashboard.html`, `pool.html`)**:
  - Up to 4 Stratum pools with weighted 60 s time-slicing on the single Nano 3S chain, automatic failover in list order (0% weight = failover backup), IPv4-first hostname resolution, low-difficulty share filtering, and per-pool reject reasons.
  - `GET`/`PUT /api/v0/pools` applies pool changes live in-process without rebooting (`GET`/`PATCH /api/v0/pool` remains Pool 1; existing `pool.conf` migrates to Pool 1 at 100%).
  - Eliminated AB-BA share-submission deadlock between `nano3s-worker` and `scheduler` under low-difficulty pools (`try_send` + bounded nonce drain + 256-slot share/command channels).
  - Full multi-pool UI in `dashboard.html` and `/pool`: popular pool preset selector (AtlasPool, CKPool, Parasite, Public Pool, Ocean, Braiins), independent manual `%` inputs with mobile numeric keypad (`inputmode="numeric"`), one-click **Split Evenly**, auto-filled Worker from Pool 1, auto `stratum+tcp://` prefixing, **Reset** unsaved edits, and live per-pool `10m`/`1h` hashrate, shares, difficulty, and weight badges on the main dashboard.
- **Canonical `/api/v0/*` REST API Alignment (`mujina-esp32/src/net_web.rs`)**:
  - Aligned `mujina-esp32` to the canonical Mujina `/api/v0/*` state tree (`MinerTelemetry`, `BoardTelemetry`, `SourceTelemetry`, `SettingsResponse`/`SettingsPatch`, `GET /api/v0/health`, and H/s `PoolsResponse`) and synced embedded `dashboard.html.gz`.
- **Dune (Arrakis) Theme (`dashboard.html`, `pool.html`, `info.html`, `led.html`, `tuning.html`, `firmware.html`, `nano3s_ui`)**:
  - Added Dune (Arrakis) theme across all web pages and the 240×240 circular Nano 3S LCD (Dune Rise bitmap fonts, Fremen raccoon mascot, chamfered cards, and mobile responsive telemetry).
- **Canaan A3197S RTOS SDK Hardening (`rtos_core`)**:
  - Ported `a3197s_set_pll_seq()`, 349-entry `a3197s_cpm_table`, Horner PVT decode, voltage-first V/F ramp (`stage6_apply_voltage_raw()` before PLL ramp), bounded non-blocking PVT polling, and `UART_ERR_BLOCK`/`CHKDROP`/`SPDLOG` error tracking.
- **Auto-Tuner & Per-Chip Tuner Suite (`nano3s*`)**:
  - Automatic Stage 2 `ChipTuner` engagement across profile/target switches, pre-emptive `(temp_cap - 3.0 °C)` per-chip thermal backoff, `< 295 mV` series-string droop guard, `540/600 MHz` envelope, SmartSpeed constant-power voltage trimming, and mutex-guarded FIFO command queues.
- **Buzzer Melodies (`peripheral::buzzer`)**:
  - Added `nokia` and `imperial_march` melodies.

## v5.2.0 (2026-11-21)
- **NerdQX Standalone Embedded Firmware (`mujina-esp32`)**:
  - Embedded firmware crate for NerdQX (ESP32-S3R8 + 4x BM1370, `192.168.4.40`).
  - Implemented 16 MB partition table with 8 MB Octal PSRAM configuration and USB-Serial-JTAG console.
  - Implemented SoftAP Wi-Fi onboarding with captive portal DNS/HTTP, serving embedded gzipped dashboard.
  - BM1370 core initialization and Stratum hashing with 1s ntime rolling, 120s sliding-window hashrate tracking, and live TPS53647 / TMP451 thermal regulation (58–61 °C sweet spot).
  - 6-screen 320x170 LCD HUD with 20 FPS display loop, live mempool.space BTC height/price over TLS, SNTP clock, and screenshot API (`PATCH /api/v0/display/screen`, `GET /api/v0/display/screenshot`).
  - Integrated 4-tier PSU presets (1A/2A/1B/4A) with fuse interlocks up to 240 W.
- **Hardware Buzzer & Sound Themes Engine (`peripheral::buzzer`, `api/v0.rs`, `dashboard.html`)**:
  - Implemented non-blocking background sound engine driving Kendryte K230 PWM piezo beeper over `/dev/input/event1` (`EV_SND`/`SND_TONE`) on Canaan Avalon Nano 3S.
  - 11 built-in melodies across 3 categories:
    - *Mining Celebrations:* `high_diff` (ascending 8-bit jackpot arpeggio C5->G6), `block_found` (Bitcoin block victory fanfare).
    - *Theme/Holiday Chimes & Anthems:* `jingle_bells` (Christmas LED), `star_spangled` (Independence Day), `marines_hymn` (United States Marine Corps anthem "From the Halls of Montezuma", authentic military march tempo 135 BPM in Eb Major), `halloween` (Bach Toccata & Fugue opening + chromatic descent), `knight_rider` (KITT synth arpeggio).
    - *Retro Video Games & Sci-Fi:* `mario` (Super Mario Bros Overworld theme), `sonic` (SEGA chant + Title Screen fanfare), `street_fighter` (Theme of World Warriors / Main Title Theme), `star_trek` (Alexander Courage Fanfare & Jerry Goldsmith TNG March Theme).
  - REST API Endpoints: `GET /api/v0/sound` (status & tune list), `POST /api/v0/sound/play` (`{"tune": "..."}` or custom `notes`), `POST /api/v0/sound/stop`, `POST /api/v0/sound/mute`.
  - Interactive "Sounds" menu modal sheet in `dashboard.html` with real-time "Now Playing" status and playback controls.
- **UBIFS Flash Protection & tmpfs Migration (`fb_page`, `fb_button`, `fb_draw`, `nano3s_ui`, `ble_setup`, `nano3s.rs`, `deploy/mujina_display_startup.sh`)**:
  - Moved ephemeral display page selection file from flash (`/mntapp/release/linux/app/fb_page`) to RAM tmpfs (`/tmp/fb_page`), permanently eliminating UBIFS `ENOSPC` errors and flash wear on the 8 MB root volume.
  - Startup script unlinks legacy `/mntapp/.../fb_page` to reclaim space/inodes and seeds `/tmp/fb_page` with `"mujina-logo"`.
  - Added explicit write-failure logging in `fb_button` instead of silently dropping errors.
  - *Behavioral Note:* Since `/tmp` resides in RAM tmpfs, the active page does not persist across cold reboots and safely resets to the boot splash screen (`mujina-logo`).
- **Circular IxTech Animated Logo Screen (`nano3s_ui`, `fb_button`, `nano3s.rs`)**:
  - Added new circular animation screen `ixlogo` placed directly before `plasma` in the button cycle (`ip -> [parasite-logo] -> ixlogo -> plasma -> mujina-logo`).
  - 150-frame, 15 FPS 10.0-second seamless loop scaled ($S=0.255$) and centered at $(120, 120)$ so that 100% of the IxTech crest and lettering stays strictly inside $R \le 108.2\text{ px}$, maintaining a $\ge 6.5\text{ px}$ buffer from the physical circular bezel ($R = 114\text{ px}$) with 0 clipped pixels.
  - Features a subtle electric violet-cyan corona rim at $R=117\text{ px}$ and 0 lit pixels outside $R=118\text{ px}$.
  - Stored as a 743.7 KB DEFLATE compressed payload (`ixlogo_anim.h`) decompressed with tiny ANSI C `tinflate` into static buffer at boot, running at <1% CPU.
- **Button Responsiveness & Zero Transition Lag (`fb_button.rs`, `driver.c`)**:
  - Changed `fb_button` page switching to fire immediately on **key-down** (`value == 1`) with 150ms debounce and synchronous 25ms buzzer confirmation click, eliminating finger-dwell delay.
  - Pre-decompresses `ixlogo` frames during boot splash (`init_ixlogo()`) to eliminate the 400ms decompression hitch on first page entry.
  - Tightened `PAGE_FILE` polling loop in `nano3s_ui` from 100ms to 25ms (40 Hz) and cached theme parsing to once per second.

## v5.1.0 (2026-11-17)
- **Core 1 Freeze Recovery, Silence Escalation & Stall Resilience (`nano3s.rs`, `nano3s_tuner_core.rs`, `nano3s_ipc_shim`)**:
  - Implemented Core 1 status age and absence monitoring (`nano3s_ipc_has_received_status`, `nano3s_ipc_status_age_ms`). When Core 1 stops sending telemetry (>60s) or has never sent status (>180s), Core 0 immediately forces fan to 100% and skips AutoTune iterations.
  - After 5 minutes of total Core 1 silence or stale status, escalates to `request_recovery_reboot("core1_stale_status")` with a 1-hour minimum suppression backoff to protect flash storage (`/data/userdata/nano/last_recovery_reboot`).
  - Added deadlock resolution for stuck paused chains: tracks consecutive paused ticks, retries `resume_from_idle()` at tick 8 (~2 min), and escalates to recovery reboot at tick 20 (~5 min).
  - Escalated `StallStage::GaveUp` in `nano3s_tuner_core.rs` (`TuneAction::RebootRecovery`) to trigger recovery reboot after 40 consecutive stalled ticks following 2 failed chain re-inits.
  - Added reboot suppression log throttling (at most once per 60s) and call-site throttling to prevent console flooding.
  - Added fan state restoration: on recovery from a stale episode, invalidates AutoTune fan cache (`invalidate_fan_cache()`) so the next tick immediately applies calculated thermal duty or restores manual duty.
- **Auto-Tuner & Power Envelope (`mujina-miner/src/board/`)**:
  - Restored persistent target mode (`power:<W>` / `hashrate:<TH/s>`) across power cycles and added warm boot recovery from the last converged `SearchMemory` setpoint (`target_memory` in `/data/userconfig/tuning.conf`) via atomic `fsync` + rename writes.
  - Scaled the instantaneous PSU safety trip per mode (`min(caps.power_w * 1.03, power_safety_w)`) and added window-mean over-cap backoff so warmup spikes do not prematurely throttle clocks while preserving per-profile limits on `Balanced`/`Quiet`.
  - Automatically resets all 12 per-chip frequency offsets (`[0; 12]`) and defaults `per_chip` tuning (`chip_tune`) to `OFF` whenever switching profiles or targets, with per-tick IPC retry until hardware acknowledges zeroed offsets.
  - Added a one-time `'warmup stall unresolved after 2 re-inits'` event when the chain stays stalled after two `ReinitChain` attempts.
  - Allowed stalled chain telemetry (`0 GH/s`, valid power, `temp_max = 0.0°C` during UART brown-outs) to emit `0.0 TH/s` metrics so `AutoTuner` advances `AVG x/20`, reverts to best, and triggers `ReinitChain` instead of freezing at `AVG 0/20`.
  - Cleared persisted `chip_offset_mhz` and `chip_tune` when disabling AutoTune (`auto_tune:off`) or switching to manual tuning (`tune:` / power-target / temp-target / autotune-hashrate).
  - Embedded and auto-provisioned `rtos_core.elf` (`sha256: 2e88ff5f2b58acbe3761a1ab083ad3c46b89b296f7491f05ca1e0970717299d1`, built from `86a64eb`) and `deploy/mujina_display_startup.sh` in `companion_binaries::sync_companion_binaries()` with `sync_all()` and a one-time reboot (`/sharefs/reboot_request` + `/sbin/reboot -f`) when `rtos_core.elf` is updated on disk during OTA bundle upgrades.
  - Added proactive rising-temperature fan pre-ramping (`dt > 0.25°C/tick` within `6°C` of target), softened cool-down damping near target (`-3%/tick` max and `28%` equilibrium floor within `4.5°C` below target), and wired `SetFanMinPercent` + proportional boost across `cap .. cap + 3°C` so mild thermal overshoots ramp smoothly instead of slamming to `100%` (reserving `100%` for `>= cap + 3°C` or missing sensors).
- **Manual Fan Arbitration & Thermal Breach Safety (`nano3s.rs`, `nano3s_auto_tune.rs`)**:
  - `PATCH /api/v0/boards/{name}/fan` with `mode: "manual"` pauses the AutoTune chip-temp fan PI loop below the thermal cap so it no longer clobbers manual fan settings on `/tmp/harness_control`.
  - Closed the loop-top race between concurrent API fan writes and `fan_tick()` by syncing `MANUAL_FAN_DUTY` at loop top and before `fan_tick()` and re-asserting `fan:manual,<duty>` on changes.
  - Preserved thermal breach protection in manual fan mode: `temp >= cap`, `SetFanFull`, or missing temperature readings force `100%` fan (`hold_full`), hold `100%` across the `cap - 5°C` release band, and restore the user's manual duty (`fan:manual,<duty>`, never `fan:auto,`) on cooldown.
- **Manual Tuning API & Web Dashboard UX (`api/v0.rs`, `dashboard.html`)**:
  - Raised manual tuning bounds in `PATCH /api/v0/boards/{name}/tuning` to match `NANO3S_ENVELOPE` (`3912 mV` max voltage, `580 MHz` max PLL domain) and rejected the forbidden `3600 mV` grid point.
  - Added `autocomplete="off"` and non-email `name` attributes to numeric tuning inputs in `dashboard.html`.
  - Redesigned `body.theme-parasite` CSS in `dashboard.html` to single `1px solid #d4d4d4` borders matching `Parasite.space`.
  - Removed unconditional `body.per_chip = true` from `applyOwner()` in `dashboard.html` so profile switches honor the backend `per_chip: false` default.
  - Updated empty tuner event log placeholder in `dashboard.html` (`warmupText`) to explain why the chain is not hashing (`"No status from the hash chain..."` when Core 1 `input_v` is missing on Nano 3S, `"Not hashing (0 GH/s)..."` at `0 GH/s`, or `"Warming up…"`).
- **Direction A Theme-Synced Circular LCD UI & Live Display API (`api/v0.rs`, `nano3s.rs`, `fb_button.rs`, `nano3s_ui`)**:
  - Added `GET /api/v0/display` and `PATCH /api/v0/display` (returning `400 Bad Request` vs `500 Internal Server Error`, atomically persisted with `sync_all()` to `/data/userconfig/theme.conf` and `/tmp/ui_theme`) synced live with the dashboard `#uitheme` selector (`cyberpunk`, `minimal`, `parasite`).
  - Re-themed all `240x240` circular LCD screens (`mujina-logo` splash, `nano3s` main mining stats, `nano3s-tuner` 12-chip thermal corona, `ip` network/RSSI screen, Parasite-only `parasite-logo` screen after `ip`, and shared `plasma` Bitcoin Plasma disk across all themes; removed `nano3s-diag` and `pizza`).
  - Added 25 FPS animated perimeter rings on `mujina-logo` and `parasite-logo` and single-border `Parasite.space` dial arcs/cards.
  - Optimized `ui_draw_radial_ticks` to a single-pass `O(ring_lut_len)` LUT traversal and added early radial bounds rejection in `ui_draw_smooth_arc`, cutting 25 FPS splash CPU load in half on K230.
  - Replaced the legacy LVGL `wifi-setup` screen in `nano3s_ui` with a 20 FPS theme-synced (`cyberpunk`, `minimal`, `parasite`) screen featuring an anti-aliased animated Bluetooth symbol and expanding radio wave arcs.
  - Fixed the `ble_setup` `"wifi-setup"` display page respawn loop (`ble_setup.rs`, `mujina_display_startup.sh`, and `companion_binaries` auto-sync of `/data/ble_setup`) so provisioned units wait for `wlan0` IP before starting BLE setup and restore `fb_page` to `nano3s` rather than overwriting the screen back to `"wifi-setup"`.
  - Committed standalone asset generator `nano3s_ui/tools/generate_firmware_ui_assets.py` (`numpy`, `pymupdf`, `Pillow`) and `nano3s_ui/tools/assets/parasite_logo.png`.

## v5.0.8 (2026-11-13)
- **Streaming OTA Firmware Upload (`mujina-miner/src/api/v0.rs`)**:
  - `POST /api/v0/firmware/bundle` and `POST /api/v0/firmware/{target}` now stream the upload to `<live_path>.new` instead of buffering the whole body in RAM, fixing the out-of-memory kill of `mujina-minerd` on 94 MB Nano 3S boards during ~21.5 MB OTA uploads.
  - Validates `\x7fELF` and `nano3s_ipc_` incrementally (including across chunk boundaries), rejects truncated streams and trailing bytes, `fsync`s staged files and the parent directory, and only renames once every section has staged successfully.
  - A process-wide upload lock returns `409 CONFLICT` ("firmware update already in progress") for concurrent uploads so a retry cannot swap a partial `.new` over the live binary.
  - Stale `*.new` files are unlinked before the free-space check and at daemon startup, so an interrupted upload no longer causes a false `507 INSUFFICIENT_STORAGE`.

## v5.0.7 (2026-11-12)
- **Unified Web UI Navigation & Layout (`dashboard.html`, `led.html`, `firmware.html`, `info.html`, `pool.html`, `tuning.html`)**:
  - Standardized all six web pages onto the unified 10-item `.menubar` (`Dashboard`, `Power`, `Tuning`, `Fan`, `Fan Curve`, `Pool`, `LED`, `Firmware`, `Display`, `Info`) and `1120px` `.wrap` container so menus never disappear or shrink when switching tabs.
  - Extended `openFromHash()` in `dashboard.html` to support `#power`, `#tuning`, `#fan`, `#curve`, `#pool`, and `#display` deep links from subpages.
- **Toggle Switches & Mobile UX**:
  - Replaced the raw `#ownContinuous` checkbox in `dashboard.html` and upgraded `#atEnable` in `tuning.html` with `44px`-tall `.toggle-row` pill switches and explicit `ON`/`OFF` state indicators.
  - Synchronized `mujina-theme` (`cyberpunk`, `minimal`, `parasite`) across all subpages, added `viewport-fit=cover`, gated `:hover` states behind `@media (hover: hover) and (pointer: fine)`, enlarged mobile form inputs/selects (`44px`, `16px` font) and LED slider thumbs (`24px`), and added instant `MJBUNDL1` header validation on file selection in `firmware.html`.

## v5.0.6 (2026-11-12)
- **LED Web UI (`led.html`)**:
  - Preserved the full `.menubar` / `.menubtn` navigation bar and `1120px` layout width on `/led` to match `/dashboard`, eliminating parent menu shrinking on desktop and mobile.
  - Prevented accidental effect selection during touch scrolling/finger movement on phones by gating `:hover` to `@media (hover: hover) and (pointer: fine)`, adding drag-cancelling tap handling (`wireTapButton`), and guarding `pollState()` against racing with local `pushState()` updates.
- **LED Effects (`nano3s.rs` & `led.html`)**:
  - Upgraded `ChaseRainbow` (`chase_rainbow`) to a Cylon-style directional comet sweep with a 3-pixel decaying tail (`[1.0, 0.55, 0.25, 0.08]`) bouncing smoothly end-to-end across a full `360°` rainbow spectrum (`40°` per LED with rotating phase).
  - Extracted shared `AnimState::advance_scanner` and `AnimState::comet_level` helpers and added unit test `anim_state_chase_rainbow_head_tail_and_spectrum`.
