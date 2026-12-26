#!/usr/bin/env python3
"""End-to-end browser UI/UX, responsiveness, and cross-page consistency test suite for ixOS.

Drives real headless Chrome over Chrome DevTools Protocol (CDP) via Python `websockets`.
Supports two modes:
  1. Offline mock mode (default): serves `mujina-miner/assets/` + realistic Nano 3S mock APIs locally.
  2. Live hardware mode (`--url http://192.168.4.55`): runs read-only UX/navigation/consistency tests
     directly against a live miner without mutating pool/tuning/LED state.

Verifies:
  - Zero render-blocking external font stylesheets on all pages
  - Every modal menu (Power, Tuning, Fan, Pool, Display, Sounds) opens fast (<250ms), renders, & closes cleanly
  - Every full-page navigation (Dashboard -> Info -> LED -> Firmware -> Dashboard) loads fast & hydrates live data
  - Cross-page header & brand consistency (`//ixOS` never capitalized to `IXOS`, uniform h1 size & menubar pill style)
  - Minimal theme tactile styling integrity (active orange pill, opacity=1, animation=none, theme persistence)
  - Interactive UX on Info (row expand, sort, Advanced Diagnostics drawer, tooltip popover + Escape)
  - Responsive layout on Desktop (1366x900) and Mobile (390x844): zero horizontal overflow & mobile card view on /info
  - Zero uncaught JS exceptions (`pageerror`) or `console.error` messages
"""

from __future__ import annotations

import argparse
import asyncio
import http.server
import json
import os
import pathlib
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
from typing import Any

import websockets

ROOT = pathlib.Path(__file__).resolve().parent.parent
ASSETS = ROOT / "mujina-miner" / "assets"

FAILURES: list[str] = []


def check(name: str, ok: bool, detail: str = "") -> None:
    if ok:
        print(f"[PASS] {name}" + (f" ({detail})" if detail else ""))
    else:
        msg = f"[FAIL] {name}" + (f" -- {detail}" if detail else "")
        print(msg)
        FAILURES.append(msg)


def find_browser() -> str:
    candidates = [
        shutil.which("google-chrome"),
        shutil.which("chromium"),
        shutil.which("chromium-browser"),
        shutil.which("chrome"),
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
    ]
    for c in candidates:
        if c and pathlib.Path(c).exists():
            return str(c)
    raise RuntimeError("No Chrome/Chromium/Edge binary found for E2E UI tests")


def pick_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


# ---------------------------------------------------------------------------
# Built-in Mock ixOS HTTP Server (for fast offline CI & local dev testing)
# ---------------------------------------------------------------------------

MOCK_SYSTEM = {
    "api": 1,
    "mode": "embedded",
    "platform": "nano3s-k230",
    "device": {"model": "Avalon Nano 3S", "can_reboot": True, "can_restart_miner": False},
    "firmware": {"distribution": "ixOS", "name": "mujina-minerd", "version": "v6.0.0", "build": "test", "update": "bundle"},
    "network": {"type": "wifi", "interface": "wlan0", "ip": "127.0.0.1", "rssi_dbm": -48, "link_mbps": None},
    "pool": {"apply": "live", "endpoint": "/api/v0/pool", "pools": "/api/v0/pools"},
    "power": {"ceiling_w": 112.0, "psu_contract_w": 140.0, "shared_rail": True},
    "boards": [
        {
            "name": "nano3s-0",
            "model": "Avalon Nano3s (A3197S x12)",
            "chips": 12,
            "caps": {
                "chip_grid": "per_chip",
                "fan": "harness",
                "fan_curve": False,
                "fan_target_temp": False,
                "fan_vreg": False,
                "manual_tuning": "/api/v0/boards/nano3s-0/tuning",
                "temps": ["asic", "outlet"],
                "tuner": "/api/v0/boards/nano3s-0/tuner",
            },
            "limits": {
                "freq_mhz": [100, 520],
                "domain_max_mhz": 580,
                "core_mv": [3392, 3912],
                "voltage_step_mv": 26,
                "forbidden_mv": [3600],
                "power_target_w": [20.0, 132.0],
            },
        }
    ],
}

MOCK_DETAIL = {
    "ipc_connected": True,
    "paused": False,
    "asics_total": 12,
    "ghsspd": 4382.4,
    "ghsmm": 4410.0,
    "spd_dh": 0.62,
    "temp_avg": 82.8,
    "temp_max": 85.4,
    "ina_bus_v": 27.82,
    "ina_current_a": 3.22,
    "ina_power_w": 89.6,
    "job_id": 0x00001234,
    "difficulty": 8192.0,
    "shares_found": 215,
    "shares_accepted": 214,
    "shares_rejected": 1,
    "pll_freq_commanded": [338, 358, 378, 398],
    "voltage_mv_commanded": 3652,
    "err_crc": 0,
    "nonce_read_err": 0,
    "nonce_bad_len": 0,
    "nonce_overflow": 0,
    "regread_err": 0,
    "chips": [
        {
            "chip": i,
            "temp_c": round(81.5 + (i % 4) * 1.1 + (2.5 if i == 9 else 0.0), 1),
            "ghsspd": round(365.0 - (i % 3) * 4.5, 1),
            "spd_dh": round(0.4 + (i % 4) * 0.25, 2),
            "volt_mv": 304.0,
            "pll_cnt": [4, 18, 46, 84],
            "pll_freq": [338, 358, 378, 398],
            "nonce_timeout": 0,
            "nonce_heartbeat": 12,
            "nonce_data": 320 + i * 3,
        }
        for i in range(12)
    ],
}

MOCK_DATA = {
    "ok": True,
    "miner_name": "Avalon Nano 3S",
    "uptime": "1h 12m",
    "paused": False,
    "fleet": {
        "boards_online": 1,
        "hashrate_ghs": 4382.4,
        "hashrate_ths": 4.3824,
        "power_w": 89.6,
        "efficiency_jth": 20.45,
        "asic_max_c": 85.4,
        "outlet_c": 51.2,
        "series": [4350.0 + i * 5.0 for i in range(6)],
    },
    "pool": {
        "connected": True,
        "url": "stratum2+tcp://ixtech-pool.xyz:3457",
        "username": "bc1qixos.nano3s",
        "difficulty": 8192,
        "best_share": 1420000000,
        "accepted": 214,
        "rejected": 1,
    },
    "boards": [
        {
            "board_name": "nano3s-0",
            "model": "Avalon Nano3s (A3197S x12)",
            "serial": "nano3s-0",
            "hashrate_ghs": 4382.4,
            "hashrate_ths": 4.3824,
            "freq_mhz": 358,
            "core_v": 3.652,
            "core_w": 89.6,
            "core_a": 3.22,
            "input_v": 27.82,
            "efficiency_jth": 20.45,
            "asic_c": 82.8,
            "outlet_c": 51.2,
            "fail_rate_pct": 0.62,
            "fans": [{"label": "Fan", "rpm": 3520, "percent": 54}],
            "series": [4350.0 + i * 5.0 for i in range(6)],
            "chips": [
                {
                    "index": i,
                    "temp_c": round(81.5 + (i % 4) * 1.1 + (2.5 if i == 9 else 0.0), 1),
                    "ghs": round(365.0 - (i % 3) * 4.5, 1),
                    "spd_dh": round(0.4 + (i % 4) * 0.25, 2),
                    "offset_mhz": 0,
                }
                for i in range(12)
            ],
        }
    ],
}


def make_mock_handler():
    state = {"theme": "minimal", "led": {"effect": "breathe", "brightness": 80, "speed": 50, "color": "#f05223"}}

    class MockHandler(http.server.BaseHTTPRequestHandler):
        def log_message(self, fmt: str, *args: Any) -> None:
            return

        def _send(self, code: int, body: bytes, ctype: str) -> None:
            self.send_response(code)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            try:
                self.wfile.write(body)
            except (BrokenPipeError, ConnectionAbortedError, ConnectionResetError):
                pass

        def _json(self, obj: Any, code: int = 200) -> None:
            self._send(code, json.dumps(obj).encode("utf-8"), "application/json; charset=utf-8")

        def do_GET(self) -> None:
            path = self.path.split("?", 1)[0]
            page_map = {
                "/": "dashboard.html",
                "/dashboard": "dashboard.html",
                "/info": "info.html",
                "/led": "led.html",
                "/firmware": "firmware.html",
                "/pool": "pool.html",
                "/tuning": "tuning.html",
            }
            if path in page_map:
                self._send(200, (ASSETS / page_map[path]).read_bytes(), "text/html; charset=utf-8")
                return
            if path == "/auth.js":
                self._send(200, (ASSETS / "auth.js").read_bytes(), "application/javascript; charset=utf-8")
                return
            if path == "/api/v0/system":
                self._json(MOCK_SYSTEM)
                return
            if path == "/nano3s-detail":
                self._json(MOCK_DETAIL)
                return
            if path == "/data":
                self._json(MOCK_DATA)
                return
            if path == "/api/v0/boards":
                self._json([
                    {
                        "name": "nano3s-0",
                        "model": "Avalon Nano3s (A3197S x12)",
                        "serial": "nano3s-0",
                        "fans": [{"name": "fan0", "rpm": 3520, "percent": 54, "target_percent": None}],
                        "temperatures": [{"name": "asic", "temperature_c": 82.8}, {"name": "outlet", "temperature_c": 51.2}],
                        "powers": [
                            {"name": "core", "voltage_v": 3.652, "current_a": 3.22, "power_w": 89.6},
                            {"name": "input", "voltage_v": 27.82, "current_a": 3.22, "power_w": 89.6},
                        ],
                        "threads": [{"name": "chain", "hashrate": 4382.4, "is_active": True}],
                    }
                ])
                return
            if path == "/api/v0/sources" or path == "/api/v0/pools":
                self._json([
                    {
                        "name": "pool-0",
                        "url": "stratum2+tcp://ixtech-pool.xyz:3457",
                        "username": "bc1qixos.nano3s",
                        "weight": 100,
                        "connected": True,
                        "difficulty": 8192,
                        "best_share": 1420000000,
                        "shares_accepted": 214,
                        "shares_rejected": 1,
                    }
                ])
                return
            if path == "/api/v0/boards/nano3s-0/tuner":
                self._json({"profile": "balanced", "continuous": False, "state": "locked", "active_freq_mhz": 358, "active_volt_mv": 3652})
                return
            if path == "/api/v0/boards/nano3s-0/tuning":
                self._json({"base_freq_mhz": 338, "core_voltage_mv": 3652, "power_target_w": 95.0, "chip_offsets_mhz": [0] * 12})
                return
            if path == "/api/v0/boards/nano3s-0/fan":
                self._json({"mode": "auto", "duty_percent": 54, "rpm": 3520})
                return
            if path == "/api/v0/psu":
                self._json({"contract_w": 140.0, "override_w": None, "safety_trip_w": 137.0, "power_target_max_w": 132.0, "input_power_w": 89.6, "input_voltage_v": 27.82, "mode": "stock"})
                return
            if path == "/api/v0/ui/theme" or path == "/theme":
                self._json({"theme": state["theme"]})
                return
            if path == "/api/v0/ui/rotation":
                self._json({"rotation": 0})
                return
            if path == "/api/v0/sound":
                self._json({"playing": None, "celebrate_best_share": True})
                return
            if path == "/api/v0/led":
                self._json(state["led"])
                return
            if path == "/api/v0/logs" or path == "/logs":
                self._json({"lines": ["[info] SV2 channel active · 4.38 TH/s"]})
                return
            if path == "/api/v0/firmware/status":
                self._json({"version": "v6.0.0", "slot": "A", "max_bytes": 4194304})
                return
            self._json({}, 200)

        def do_POST(self) -> None:
            length = int(self.headers.get("Content-Length", "0") or "0")
            body = self.rfile.read(length) if length > 0 else b"{}"
            try:
                data = json.loads(body.decode("utf-8"))
            except Exception:
                data = {}
            path = self.path.split("?", 1)[0]
            if "theme" in path and "theme" in data:
                state["theme"] = data["theme"]
            if path == "/api/v0/led":
                state["led"].update(data)
            self._json({"ok": True})

        def do_PATCH(self) -> None:
            self.do_POST()

        def do_PUT(self) -> None:
            self.do_POST()

    return MockHandler


# ---------------------------------------------------------------------------
# Minimal Chrome DevTools Protocol (CDP) Client
# ---------------------------------------------------------------------------

class CDPPage:
    def __init__(self, ws: websockets.WebSocketClientProtocol) -> None:
        self.ws = ws
        self._id = 0
        self._pending: dict[int, asyncio.Future] = {}
        self.console_errors: list[str] = []
        self.page_errors: list[str] = []
        self._load_event = asyncio.Event()
        self._reader_task = asyncio.create_task(self._read_loop())

    async def _read_loop(self) -> None:
        try:
            async for raw in self.ws:
                msg = json.loads(raw)
                if "id" in msg:
                    fut = self._pending.pop(msg["id"], None)
                    if fut and not fut.done():
                        if "error" in msg:
                            fut.set_exception(RuntimeError(str(msg["error"])))
                        else:
                            fut.set_result(msg.get("result", {}))
                else:
                    method = msg.get("method", "")
                    params = msg.get("params", {})
                    if method == "Page.loadEventFired":
                        self._load_event.set()
                    elif method == "Runtime.exceptionThrown":
                        details = params.get("exceptionDetails", {})
                        text = details.get("text", "")
                        exc = details.get("exception", {}).get("description", "")
                        self.page_errors.append(f"{text}: {exc}".strip(": "))
                    elif method == "Runtime.consoleAPICalled" and params.get("type") == "error":
                        args = " ".join(str(a.get("value", a.get("description", ""))) for a in params.get("args", []))
                        self.console_errors.append(args)
        except Exception:
            pass

    async def call(self, method: str, params: dict[str, Any] | None = None) -> dict[str, Any]:
        self._id += 1
        cid = self._id
        fut: asyncio.Future = asyncio.get_running_loop().create_future()
        self._pending[cid] = fut
        await self.ws.send(json.dumps({"id": cid, "method": method, "params": params or {}}))
        return await asyncio.wait_for(fut, timeout=15.0)

    async def eval(self, expr: str) -> Any:
        res = await self.call("Runtime.evaluate", {"expression": expr, "returnByValue": True, "awaitPromise": True})
        if "exceptionDetails" in res:
            raise RuntimeError(f"JS eval error: {res['exceptionDetails']}")
        return res.get("result", {}).get("value")

    async def set_viewport(self, width: int, height: int, mobile: bool = False) -> None:
        await self.call(
            "Emulation.setDeviceMetricsOverride",
            {"width": width, "height": height, "deviceScaleFactor": 2 if mobile else 1, "mobile": mobile},
        )

    async def navigate(self, url: str) -> float:
        self._load_event.clear()
        t0 = time.perf_counter()
        await self.call("Page.navigate", {"url": url})
        await asyncio.wait_for(self._load_event.wait(), timeout=10.0)
        return (time.perf_counter() - t0) * 1000.0

    async def wait_for_js(self, predicate_js: str, timeout_s: float = 5.0) -> float:
        t0 = time.perf_counter()
        deadline = t0 + timeout_s
        while time.perf_counter() < deadline:
            if await self.eval(predicate_js):
                return (time.perf_counter() - t0) * 1000.0
            await asyncio.sleep(0.03)
        raise TimeoutError(f"Timed out waiting for: {predicate_js}")

    async def click_and_wait_nav(self, selector: str) -> float:
        self._load_event.clear()
        t0 = time.perf_counter()
        clicked = await self.eval(
            f"(() => {{ const el = document.querySelector({json.dumps(selector)}); if (!el) return false; el.click(); return true; }})()"
        )
        if not clicked:
            raise RuntimeError(f"Element not found for click: {selector}")
        await asyncio.wait_for(self._load_event.wait(), timeout=10.0)
        return (time.perf_counter() - t0) * 1000.0

    async def close(self) -> None:
        self._reader_task.cancel()
        await self.ws.close()


async def run_suite(base_url: str, live_mode: bool) -> int:
    browser = find_browser()
    cdp_port = pick_free_port()
    user_data = tempfile.mkdtemp(prefix="ixos_cdp_")
    proc = subprocess.Popen(
        [
            browser,
            "--headless=new",
            "--disable-gpu",
            "--no-first-run",
            "--no-default-browser-check",
            f"--remote-debugging-port={cdp_port}",
            f"--user-data-dir={user_data}",
            "about:blank",
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        # Wait for CDP HTTP endpoint
        ws_url = None
        for _ in range(50):
            try:
                with urllib.request.urlopen(f"http://127.0.0.1:{cdp_port}/json", timeout=1) as resp:
                    targets = json.loads(resp.read().decode("utf-8"))
                page_targets = [t for t in targets if t.get("type") == "page" and t.get("webSocketDebuggerUrl")]
                if page_targets:
                    ws_url = page_targets[0]["webSocketDebuggerUrl"]
                    break
            except Exception:
                await asyncio.sleep(0.1)
        if not ws_url:
            raise RuntimeError("Chrome CDP endpoint did not come up")

        async with websockets.connect(ws_url, max_size=16 * 1024 * 1024) as ws:
            page = CDPPage(ws)
            await page.call("Page.enable")
            await page.call("Runtime.enable")
            await page.set_viewport(1366, 900, mobile=False)

            # Budget thresholds (tight in mock mode, generous enough for Wi-Fi on live Nano 3S)
            nav_budget_ms = 1800.0 if live_mode else 700.0
            hydrate_budget_ms = 1800.0 if live_mode else 600.0

            # 1. Load Dashboard and switch to Minimal theme (in localStorage without mutating live device if live_mode)
            t_dash = await page.navigate(f"{base_url}/dashboard")
            await page.eval("localStorage.setItem('mujina-theme', 'minimal'); document.body.className = document.body.className.replace(/theme-\\w+/g, 'theme-minimal');")
            t_dash = await page.navigate(f"{base_url}/dashboard")
            await page.wait_for_js("document.querySelectorAll('#menubar .menubtn').length >= 4", timeout_s=5.0)
            check("Dashboard initial load responsiveness", t_dash <= nav_budget_ms, f"{t_dash:.0f} ms")

            async def inspect_page_consistency(page_name: str, expected_active_text: str) -> dict[str, Any]:
                info = await page.eval(
                    """(() => {
                      const h1 = document.querySelector('h1');
                      const h1s = h1 ? getComputedStyle(h1) : null;
                      const nav = document.querySelector('.menubar');
                      const onBtn = document.querySelector('.menubar .menubtn.on');
                      const onStyle = onBtn ? getComputedStyle(onBtn) : null;
                      const blockingFonts = Array.from(document.querySelectorAll('link[rel="stylesheet"]')).filter(l => {
                        const h = l.getAttribute('href') || '';
                        const isExtFont = h.includes('fonts.googleapis.com') || h.includes('fonts.cdnfonts.com');
                        const hasAsync = (l.getAttribute('onload') || '').includes('media');
                        return isExtFont && !hasAsync;
                      }).map(l => l.getAttribute('href'));
                      return {
                        bodyClass: document.body.className,
                        h1Text: h1 ? h1.textContent.trim() : '',
                        h1Transform: h1s ? h1s.textTransform : '',
                        h1FontSize: h1s ? parseFloat(h1s.fontSize) : 0,
                        hasNav: !!nav,
                        activeText: onBtn ? onBtn.textContent.trim() : '',
                        activeOpacity: onStyle ? parseFloat(onStyle.opacity) : 0,
                        activeAnim: onStyle ? onStyle.animationName : '',
                        activeColor: onStyle ? onStyle.color : '',
                        blockingFonts,
                        overflowX: document.documentElement.scrollWidth - window.innerWidth,
                      };
                    })()"""
                )
                check(
                    f"[{page_name}] zero render-blocking external font stylesheets",
                    len(info["blockingFonts"]) == 0,
                    f"blocking={info['blockingFonts']}" if info["blockingFonts"] else "async/non-blocking",
                )
                check(
                    f"[{page_name}] header preserves '//ixOS' casing (not capitalized 'IXOS')",
                    info["h1Transform"] == "none" and "ixOS" in info["h1Text"] and "IXOS" not in info["h1Text"],
                    f"text={info['h1Text']!r}, textTransform={info['h1Transform']!r}",
                )
                check(
                    f"[{page_name}] Minimal theme active & menubar active pill crisp",
                    "theme-minimal" in info["bodyClass"]
                    and info["activeText"].lower() == expected_active_text.lower()
                    and info["activeOpacity"] >= 0.99
                    and info["activeAnim"] == "none"
                    and info["activeColor"] == "rgb(255, 255, 255)",
                    f"active={info['activeText']!r}, opa={info['activeOpacity']}, anim={info['activeAnim']}, color={info['activeColor']}",
                )
                check(
                    f"[{page_name}] desktop zero horizontal overflow",
                    info["overflowX"] <= 2,
                    f"overflow={info['overflowX']}px",
                )
                return info

            dash_meta = await inspect_page_consistency("Dashboard", "Dashboard")

            # Verify Clock Zones are hidden by default on main dashboard cards
            await page.wait_for_js("document.querySelectorAll('.chip-zone-row').length >= 1", timeout_s=5.0)
            cz_default = await page.eval(
                """(() => {
                  const row = document.querySelector('.chip-zone-row');
                  const leg = document.querySelector('.chip-legend-zones');
                  return {
                    bodyHasClass: document.body.classList.contains('show-chip-zones'),
                    rowDisplay: row ? getComputedStyle(row).display : 'missing',
                    legDisplay: leg ? getComputedStyle(leg).display : 'missing',
                  };
                })()"""
            )
            check(
                "[Dashboard] Clock Zones hidden by default (toggle OFF)",
                not cz_default["bodyHasClass"]
                and cz_default["rowDisplay"] == "none"
                and cz_default["legDisplay"] == "none",
                str(cz_default),
            )

            # 2. Walk EVERY modal menu on Dashboard and verify fast open, visible content, and close
            modal_menus = ["power", "tuning", "fan", "pool", "display", "sound"]
            for m in modal_menus:
                visible = await page.eval(
                    f"(() => {{ const b = document.querySelector('#menubar .menubtn[data-menu=\"{m}\"]'); return !!b && getComputedStyle(b).display !== 'none'; }})()"
                )
                if not visible:
                    print(f"[SKIP] Modal menu '{m}' hidden by device capabilities")
                    continue
                t0 = time.perf_counter()
                await page.eval(f"document.querySelector('#menubar .menubtn[data-menu=\"{m}\"]').click()")
                await page.wait_for_js(f"document.getElementById('menu-{m}').classList.contains('show')", timeout_s=2.0)
                open_ms = (time.perf_counter() - t0) * 1000.0
                sheet_ok = await page.eval(
                    f"(() => {{ const s = document.querySelector('#menu-{m} .sheet'); if (!s) return false; const r = s.getBoundingClientRect(); return r.width > 200 && r.height > 100; }})()"
                )
                check(f"[Dashboard modal:{m}] opens fast & renders cleanly", open_ms <= 250.0 and sheet_ok, f"{open_ms:.0f} ms")

                # Extra interactive check inside Tuning modal: Advanced Manual Tuning drawer
                if m == "tuning":
                    await page.eval("document.getElementById('tuneAdvToggle').click()")
                    adv_open = await page.eval("document.getElementById('tuneAdvDrawer').classList.contains('open')")
                    check("[Dashboard modal:tuning] Advanced Manual Tuning drawer toggles", adv_open)
                    await page.eval("document.getElementById('tuneAdvToggle').click()")

                # Extra interactive check inside Display modal (mock mode tests all 4 theme switches; live mode verifies swatches)
                if m == "display":
                    if not live_mode:
                        all_ok = True
                        for th in ["cyberpunk", "parasite", "dune", "minimal"]:
                            await page.eval(f"document.querySelector('#themeSwatches .theme-swatch[data-theme=\"{th}\"]').click()")
                            cls = await page.eval("document.body.className")
                            if f"theme-{th}" not in cls:
                                all_ok = False
                        check("[Dashboard modal:display] all 4 theme swatches switch cleanly", all_ok)
                    else:
                        sw_cnt = await page.eval("document.querySelectorAll('#themeSwatches .theme-swatch').length")
                        check("[Dashboard modal:display] all 4 theme swatches rendered", sw_cnt == 4, f"count={sw_cnt}")

                # Close modal via Close button
                await page.eval(f"document.querySelector('#menu-{m} .sheetclose').click()")
                closed = await page.eval(f"!document.getElementById('menu-{m}').classList.contains('show')")
                check(f"[Dashboard modal:{m}] closes cleanly", closed)

            # 3. Click through Dashboard -> Info -> LED -> Firmware -> Dashboard
            t_info_nav = await page.click_and_wait_nav('.menubar a[href="/info"]')
            t_info_data = await page.wait_for_js("document.querySelectorAll('tr.chip-row').length >= 1", timeout_s=5.0)
            info_meta = await inspect_page_consistency("Info", "Info")
            check(
                "[Info] fast click-to-data responsiveness",
                t_info_nav <= nav_budget_ms and t_info_data <= hydrate_budget_ms,
                f"nav={t_info_nav:.0f} ms, hydrate={t_info_data:.0f} ms",
            )
            check(
                "[Info] h1 font-size matches Dashboard",
                abs(info_meta["h1FontSize"] - dash_meta["h1FontSize"]) <= 1.0,
                f"dashboard={dash_meta['h1FontSize']}px, info={info_meta['h1FontSize']}px",
            )

            # Info interactive UX checks: expand chip row, sort column, toggle Advanced Diagnostics, tooltip + Escape
            await page.eval("document.querySelector('tr.chip-row').click()")
            has_detail = await page.eval("document.querySelectorAll('tr.chip-detail-row').length === 1")
            check("[Info UX] clicking chip row expands detail row", has_detail)

            await page.eval("document.querySelector('th.sortable[data-sort=\"temp\"]').click()")
            sort_ind = await page.eval("document.querySelector('th.sortable[data-sort=\"temp\"] .sort-ind')?.textContent || ''")
            check("[Info UX] clicking sortable column header sorts table", sort_ind in ("▲", "▼"), f"ind={sort_ind!r}")

            was_open = await page.eval("document.getElementById('advDrawer').classList.contains('open')")
            await page.eval("document.getElementById('advToggle').click()")
            now_open = await page.eval("document.getElementById('advDrawer').classList.contains('open')")
            check("[Info UX] Advanced Diagnostics drawer toggles", now_open != was_open)
            await page.eval("document.getElementById('advToggle').click()")

            await page.eval("document.querySelector('.info-tip').click()")
            pop_vis = await page.eval("document.getElementById('tipPopover')?.style.display === 'block'")
            await page.eval("document.dispatchEvent(new KeyboardEvent('keydown', {key: 'Escape'}))")
            pop_gone = await page.eval("document.getElementById('tipPopover')?.style.display !== 'block'")
            check("[Info UX] tooltip popover opens on click & dismisses on Escape", pop_vis and pop_gone)

            # Info UX: Show Clock Zones on Dashboard toggle (default OFF -> toggle ON -> persists to /dashboard)
            cz_info_def = await page.eval(
                """(() => {
                  const chk = document.getElementById('showChipZonesToggle');
                  const st = document.getElementById('showChipZonesState');
                  return { checked: chk ? chk.checked : null, stateText: st ? st.textContent.trim() : '' };
                })()"""
            )
            check(
                "[Info UX] Show Clock Zones toggle defaults to OFF",
                cz_info_def["checked"] is False and cz_info_def["stateText"] == "OFF",
                str(cz_info_def),
            )
            await page.eval("document.getElementById('showChipZonesToggle').click()")
            cz_info_on = await page.eval(
                """(() => {
                  const chk = document.getElementById('showChipZonesToggle');
                  const st = document.getElementById('showChipZonesState');
                  return {
                    checked: chk ? chk.checked : null,
                    stateText: st ? st.textContent.trim() : '',
                    stored: localStorage.getItem('ixos.showChipZones'),
                  };
                })()"""
            )
            check(
                "[Info UX] Show Clock Zones toggle turns ON & persists",
                cz_info_on["checked"] is True and cz_info_on["stateText"] == "ON" and cz_info_on["stored"] == "1",
                str(cz_info_on),
            )

            # Info -> LED
            t_led_nav = await page.click_and_wait_nav('.menubar a[href="/led"]')
            led_meta = await inspect_page_consistency("LED", "LED")
            check("[LED] fast navigation responsiveness", t_led_nav <= nav_budget_ms, f"nav={t_led_nav:.0f} ms")
            check(
                "[LED] h1 font-size matches Dashboard",
                abs(led_meta["h1FontSize"] - dash_meta["h1FontSize"]) <= 1.0,
                f"dashboard={dash_meta['h1FontSize']}px, led={led_meta['h1FontSize']}px",
            )

            # LED -> Firmware
            t_fw_nav = await page.click_and_wait_nav('.menubar a[href="/firmware"]')
            fw_meta = await inspect_page_consistency("Firmware", "Firmware")
            check("[Firmware] fast navigation responsiveness", t_fw_nav <= nav_budget_ms, f"nav={t_fw_nav:.0f} ms")
            check(
                "[Firmware] h1 font-size matches Dashboard",
                abs(fw_meta["h1FontSize"] - dash_meta["h1FontSize"]) <= 1.0,
                f"dashboard={dash_meta['h1FontSize']}px, firmware={fw_meta['h1FontSize']}px",
            )

            # Firmware -> Dashboard (verify Info's Show Clock Zones ON took effect on Dashboard!)
            t_back = await page.click_and_wait_nav('.menubar a[href="/dashboard"]')
            check("[Firmware -> Dashboard] fast return navigation", t_back <= nav_budget_ms, f"nav={t_back:.0f} ms")
            await page.wait_for_js("document.querySelectorAll('.chip-zone-row').length >= 1", timeout_s=5.0)
            cz_dash_on = await page.eval(
                """(() => {
                  const row = document.querySelector('.chip-zone-row');
                  const leg = document.querySelector('.chip-legend-zones');
                  return {
                    bodyHasClass: document.body.classList.contains('show-chip-zones'),
                    rowDisplay: row ? getComputedStyle(row).display : 'missing',
                    legDisplay: leg ? getComputedStyle(leg).display : 'missing',
                  };
                })()"""
            )
            check(
                "[Dashboard] Clock Zones visible after enabling toggle in Info",
                cz_dash_on["bodyHasClass"]
                and cz_dash_on["rowDisplay"] != "none"
                and cz_dash_on["legDisplay"] != "none",
                str(cz_dash_on),
            )
            # Clean up toggle back to OFF via Info so default state is restored
            await page.click_and_wait_nav('.menubar a[href="/info"]')
            await page.wait_for_js("!!document.getElementById('showChipZonesToggle')", timeout_s=5.0)
            await page.eval("document.getElementById('showChipZonesToggle').click()")
            cz_reset = await page.eval("localStorage.getItem('ixos.showChipZones')")
            check("[Info UX] Show Clock Zones toggle resets cleanly to OFF", cz_reset == "0", f"stored={cz_reset!r}")

            # 4. Mobile responsiveness checks (390x844) across Dashboard, Info, LED, Firmware
            await page.set_viewport(390, 844, mobile=True)
            for path, label in [("/dashboard", "Dashboard"), ("/info", "Info"), ("/led", "LED"), ("/firmware", "Firmware")]:
                await page.navigate(f"{base_url}{path}")
                if path == "/info":
                    await page.wait_for_js("document.querySelectorAll('.ov-card').length >= 1", timeout_s=5.0)
                    mobile_cards_ok = await page.eval(
                        "getComputedStyle(document.querySelector('.ov-cards')).display === 'flex' && getComputedStyle(document.querySelector('.ov-table-wrap')).display === 'none'"
                    )
                    check("[Mobile 390px /info] switches from table to mobile cards", mobile_cards_ok)
                ov = await page.eval("document.documentElement.scrollWidth - window.innerWidth")
                check(f"[Mobile 390px {label}] zero horizontal overflow", ov <= 2, f"overflow={ov}px")

            # 5. Zero JS errors / console errors across the entire tour
            # Filter out expected offline font network errors if any, keep all JS/runtime errors
            real_console_errs = [e for e in page.console_errors if "fonts." not in e and "cdnfonts" not in e]
            check("Zero uncaught JS page errors across all menus", len(page.page_errors) == 0, "; ".join(page.page_errors))
            check("Zero JS console.error messages across all menus", len(real_console_errs) == 0, "; ".join(real_console_errs))

            await page.close()
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except Exception:
            proc.kill()
        shutil.rmtree(user_data, ignore_errors=True)

    print(f"\nE2E Summary: {len(FAILURES)} failure(s).")
    return 1 if FAILURES else 0


def main() -> int:
    parser = argparse.ArgumentParser(description="ixOS end-to-end UI/UX & responsiveness browser test suite")
    parser.add_argument("--url", default=None, help="Run against a live miner URL (e.g. http://192.168.4.55)")
    args = parser.parse_args()

    if args.url:
        base_url = args.url.rstrip("/")
        print(f"Running E2E UI tests against LIVE device: {base_url}")
        return asyncio.run(run_suite(base_url, live_mode=True))

    port = pick_free_port()
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", port), make_mock_handler())
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    try:
        base_url = f"http://127.0.0.1:{port}"
        print(f"Running E2E UI tests against local mock server: {base_url}")
        return asyncio.run(run_suite(base_url, live_mode=False))
    finally:
        srv.shutdown()
        srv.server_close()


if __name__ == "__main__":
    sys.exit(main())
