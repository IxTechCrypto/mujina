#!/usr/bin/env python3
"""UI <-> Backend contract & regression test suite for ixOS (mujina).

Checks for drift between embedded HTML assets and Rust validation/constants:
  1. dashboard.html <-> mujina-dashboard/dashboard.html byte parity
  2. Every data-tune button exists in buzzer.rs AVAILABLE_TUNES
  3. Live Tuning HTML/JS bounds match Rust MAX_DOMAIN_MHZ & NANO3S_ENVELOPE
  4. Every forbidden voltage in NANO3S_ENVELOPE is referenced in the UI hint/guard
  5. Every TUNE_PRESETS entry satisfies backend validate_board_tuning rules
  6. Live Tuning persistence (localStorage ixos.tuning.last.) & auto-custom edit hook
  7. validate_board_tuning returns readable error strings (not bare StatusCode::BAD_REQUEST)
  8. info.html has no BM1370 references; dashboard.html gates A3197S bands on nano3s
  9. All inline <script> blocks across dashboard/info/led/firmware pass `node --check`
"""

from __future__ import annotations

import pathlib
import re
import shutil
import subprocess
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parent.parent
ASSETS = ROOT / "mujina-miner" / "assets"
DASH = ASSETS / "dashboard.html"
DASH_SYNC = ROOT / "mujina-dashboard" / "dashboard.html"
INFO = ASSETS / "info.html"
BUZZER = ROOT / "mujina-miner" / "src" / "peripheral" / "buzzer.rs"
TUNE_RS = ROOT / "mujina-miner" / "src" / "board" / "nano3s_auto_tune.rs"
V0_RS = ROOT / "mujina-miner" / "src" / "api" / "v0.rs"

FAILURES: list[str] = []


def check(name: str, ok: bool, detail: str = "") -> None:
    if ok:
        print(f"[PASS] {name}")
    else:
        msg = f"[FAIL] {name}" + (f" -- {detail}" if detail else "")
        print(msg)
        FAILURES.append(msg)


def input_bounds(html: str, elem_id: str) -> tuple[float, float]:
    m = re.search(rf'<input[^>]*id="{re.escape(elem_id)}"[^>]*>', html)
    if not m:
        raise ValueError(f"missing input #{elem_id}")
    tag = m.group(0)
    mn = float(re.search(r'min="([0-9.]+)"', tag).group(1))
    mx = float(re.search(r'max="([0-9.]+)"', tag).group(1))
    return mn, mx


def main() -> int:
    dash_txt = DASH.read_text(encoding="utf-8")
    dash_sync_txt = DASH_SYNC.read_text(encoding="utf-8")
    info_txt = INFO.read_text(encoding="utf-8")
    buzzer_txt = BUZZER.read_text(encoding="utf-8")
    tune_txt = TUNE_RS.read_text(encoding="utf-8")
    v0_txt = V0_RS.read_text(encoding="utf-8")

    # 1. Dashboard parity
    check(
        "dashboard.html parity with mujina-dashboard/dashboard.html",
        dash_txt == dash_sync_txt,
        "files differ; copy mujina-miner/assets/dashboard.html to mujina-dashboard/dashboard.html",
    )

    # 2. Sound button <-> buzzer.rs AVAILABLE_TUNES
    m_avail = re.search(r"AVAILABLE_TUNES[^=]*=\s*&\[(.*?)\];", buzzer_txt, re.S)
    avail_tunes = set(re.findall(r'"([^"]+)"', m_avail.group(1))) if m_avail else set()
    ui_tunes = set(re.findall(r'data-tune="([^"]+)"', dash_txt))
    missing_tunes = sorted(ui_tunes - avail_tunes)
    check(
        f"all {len(ui_tunes)} UI data-tune buttons exist in buzzer.rs",
        bool(avail_tunes) and not missing_tunes,
        f"missing in buzzer.rs: {missing_tunes}",
    )

    # 3. Extract Rust Nano 3S tuning constants
    max_dom_mhz = int(re.search(r"const MAX_DOMAIN_MHZ:\s*u32\s*=\s*(\d+);", tune_txt).group(1))
    min_mv = int(re.search(r"min_voltage_mv:\s*(\d+),", tune_txt).group(1))
    max_mv = int(re.search(r"max_voltage_mv:\s*(\d+),", tune_txt).group(1))
    step_mv = int(re.search(r"const VOLT_STEP_MV:\s*i32\s*=\s*(\d+);", tune_txt).group(1))
    forb_m = re.search(r"forbidden_voltages_mv:\s*&\[([^\]]*)\]", tune_txt)
    forbidden_mv = [int(x.strip()) for x in forb_m.group(1).split(",") if x.strip()]

    # Verify HTML input bounds vs Rust
    f_min, f_max = input_bounds(dash_txt, "tuneFreq")
    check(
        f"tuneFreq max ({f_max:g}) + 60 <= MAX_DOMAIN_MHZ ({max_dom_mhz})",
        f_min >= 100 and (f_max + 60) <= max_dom_mhz,
        f"base {f_max:g} + 60 = {f_max + 60:g} exceeds {max_dom_mhz}",
    )

    v_min, v_max = input_bounds(dash_txt, "tuneVolt")
    volt_tag = re.search(r'<input[^>]*id="tuneVolt"[^>]*>', dash_txt).group(0)
    v_step = int(re.search(r'step="(\d+)"', volt_tag).group(1))
    check(
        f"tuneVolt bounds ({v_min:g}-{v_max:g} mV, step {v_step}) match Rust ({min_mv}-{max_mv} mV, step {step_mv})",
        v_min == min_mv and v_max == max_mv and v_step == step_mv,
        f"got {v_min:g}-{v_max:g} step {v_step}",
    )

    # 4. Forbidden voltages documented & guarded in UI (static fallback + dynamic limits)
    for fv in forbidden_mv:
        check(
            f"UI mentions and guards forbidden voltage {fv} mV",
            str(fv) in dash_txt and ("forbMv.indexOf(volt)" in dash_txt or f"volt === {fv}" in dash_txt),
            f"{fv} mV missing from dashboard.html hint/guard",
        )

    # 4b. Single source of truth: /api/v0/system exports Nano 3S limits directly from Rust constants
    sys_rs = (ROOT / "mujina-miner" / "src" / "api" / "system.rs").read_text(encoding="utf-8")
    check(
        "system.rs exports Nano 3S limits from MAX_DOMAIN_MHZ & NANO3S_ENVELOPE",
        "MAX_DOMAIN_MHZ" in sys_rs and "forbidden_voltages_mv" in sys_rs and '"power_target_w"' in sys_rs,
        "system.rs missing dynamic limits export",
    )

    # Power target default bounds match nano3s_auto_tune.rs
    rust_pt_min = float(re.search(r"const POWER_TARGET_MIN_W:\s*f64\s*=\s*([0-9.]+);", tune_txt).group(1))
    rust_safety_w = float(re.search(r"const POWER_TARGET_SAFETY_W:\s*f64\s*=\s*([0-9.]+);", tune_txt).group(1))
    rust_deadband_w = float(re.search(r"const POWER_TARGET_DEADBAND_W:\s*f64\s*=\s*([0-9.]+);", tune_txt).group(1))
    rust_pt_max = rust_safety_w - rust_deadband_w
    ui_pt_min, ui_pt_max = input_bounds(dash_txt, "tunePowerTarget")
    check(
        f"tunePowerTarget bounds ({ui_pt_min:g}-{ui_pt_max:g} W) match Rust default ({rust_pt_min:g}-{rust_pt_max:g} W)",
        ui_pt_min == rust_pt_min and ui_pt_max == rust_pt_max,
        f"got {ui_pt_min:g}-{ui_pt_max:g}",
    )

    # 5. All TUNE_PRESETS satisfy Rust validate_board_tuning rules + 26 mV grid alignment
    anchor_mv = int(re.search(r"const VOLT_GRID_ANCHOR_MV:\s*i32\s*=\s*(\d+);", tune_txt).group(1))
    presets_block = re.search(r"const TUNE_PRESETS\s*=\s*\{(.*?)\};", dash_txt, re.S)
    presets = re.findall(
        r"'[^']+':\s*\{\s*freq:\s*\[([0-9,\s]+)\],\s*volt:\s*(\d+),\s*power_target:\s*([0-9.]+)",
        presets_block.group(1) if presets_block else "",
    )
    bad_presets = []
    for freqs_s, volt_s, pt_s in presets:
        freqs = [int(x.strip()) for x in freqs_s.split(",")]
        volt = int(volt_s)
        pt = float(pt_s)
        if not (all(100 <= f <= max_dom_mhz for f in freqs) and freqs == sorted(freqs)):
            bad_presets.append(f"bad freqs {freqs}")
        if not (min_mv <= volt <= max_mv) or volt in forbidden_mv or ((volt - anchor_mv) % step_mv != 0):
            bad_presets.append(f"bad volt {volt}")
        if not (rust_pt_min <= pt <= rust_pt_max):
            bad_presets.append(f"bad power_target {pt}")
    check(
        f"all {len(presets)} TUNE_PRESETS satisfy backend tuning validator & {step_mv}mV grid",
        bool(presets) and not bad_presets,
        "; ".join(bad_presets),
    )

    # 6. Live Tuning persistence & auto-custom edit hook
    check(
        "Live Tuning persists last applied settings in localStorage",
        "ixos.tuning.last." in dash_txt and "restoreLastTuning" in dash_txt and "markTuneCustom" in dash_txt,
        "missing save/restore/markTuneCustom hooks",
    )

    # 7. validate_board_tuning returns descriptive strings on HTTP 400
    fn_m = re.search(r"fn validate_board_tuning\(.*?\n\}", v0_txt, re.S)
    fn_body = fn_m.group(0) if fn_m else ""
    check(
        "validate_board_tuning returns readable error strings (no bare StatusCode::BAD_REQUEST)",
        bool(fn_body) and "Result<(), (StatusCode, String)>" in fn_body and "Err(StatusCode::BAD_REQUEST)" not in fn_body,
        "found bare StatusCode::BAD_REQUEST",
    )

    # 8. Chip labeling & board gating
    check("info.html contains zero BM1370 references", "BM1370" not in info_txt)
    check(
        "dashboard.html gates A3197S temp/DH bands on boardFamily() === 'nano3s'",
        "boardFamily() === 'nano3s'" in dash_txt and "function chipTempBands()" in dash_txt,
    )

    # 8b. PsuStatusResponse fields & Nano 3S Input Power labels (#315)
    types_rs = (ROOT / "mujina-miner" / "src" / "api_client" / "types.rs").read_text(encoding="utf-8")
    psu_m = re.search(r"pub struct PsuStatusResponse\s*\{.*?\n\}", types_rs, re.S)
    psu_body = psu_m.group(0) if psu_m else ""
    req_psu_fields = ["safety_trip_w", "power_target_max_w", "input_power_w"]
    missing_psu = [f for f in req_psu_fields if f"pub {f}:" not in psu_body]
    check(
        "PsuStatusResponse exports safety_trip_w, power_target_max_w, input_power_w",
        bool(psu_body) and not missing_psu,
        f"missing: {missing_psu}",
    )
    check(
        "dashboard.html relabels power readouts to 'Input Power' on nano3s",
        "'Input Power'" in dash_txt and "powerLimitsBox" in dash_txt and "pwrLiveWLabel" in dash_txt and "corewLabel" in dash_txt,
        "missing Input Power label or powerLimitsBox wiring",
    )
    check(
        "saved settings hydrate on refresh for nano3s (GET /fan + GET /tuning)",
        "async fn get_board_fan(" in v0_txt
        and "async fn get_board_tuning(" in v0_txt
        and "caps.fan !== 'harness'" in dash_txt
        and "loadTuningState(" in dash_txt,
        "missing GET /fan, GET /tuning, or harness fan hydrate",
    )
    check(
        "live power target bounds shared via syncPowerTargetBounds and powerLimitsLink opens power modal",
        dash_txt.count("syncPowerTargetBounds(") >= 3
        and "openMenu('power')" in dash_txt
        and "PSU_POWER_TARGET_MAX_W" in dash_txt,
        "missing shared syncPowerTargetBounds or openMenu('power') on powerLimitsLink",
    )

    # 9. JS syntax check on all inline <script> blocks (warn loudly if node unavailable)
    if shutil.which("node") is None:
        print("[WARN] node not found in PATH — JS syntax check DID NOT RUN")
    else:
        js_ok = True
        js_err = ""
        for page in ["dashboard.html", "info.html", "led.html", "firmware.html"]:
            p = ASSETS / page
            if not p.exists():
                continue
            html = p.read_text(encoding="utf-8")
            for idx, script in enumerate(re.findall(r"<script>(.*?)</script>", html, re.S)):
                with tempfile.NamedTemporaryFile("w", suffix=".js", delete=False, encoding="utf-8") as tmp:
                    tmp.write(script)
                    tp = pathlib.Path(tmp.name)
                try:
                    r = subprocess.run(["node", "--check", str(tp)], capture_output=True, text=True)
                    if r.returncode != 0:
                        js_ok = False
                        js_err = f"{page}[{idx}]: {r.stderr.strip()}"
                finally:
                    tp.unlink(missing_ok=True)
        check("inline <script> syntax check (node --check) across UI pages", js_ok, js_err)

    print(f"\nSummary: {len(FAILURES)} failure(s).")
    return 1 if FAILURES else 0


if __name__ == "__main__":
    sys.exit(main())
