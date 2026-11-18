"""Live cyberpunk dashboard for mujina-minerd, driven by the REST API.

Polls http://127.0.0.1:7785/api/v0/miner and serves an auto-refreshing
neon dashboard: a fleet overview (aggregated across every board the
daemon reports) plus per-board tabs with full telemetry.

    python dashboard.py
    -> open http://127.0.0.1:8088
"""
import json, math, urllib.request, urllib.parse, urllib.error, http.server, socketserver, threading, time, os, subprocess, tempfile

API_ROOT = "http://127.0.0.1:7785/api/v0"
API = API_ROOT + "/miner"
PORT = 8088
_BOARD_HISTORY = {}  # board_name -> rolling hashrate samples in GH/s
_FLEET_HISTORY = []  # rolling aggregate hashrate samples in GH/s
_HIST_LOCK = threading.Lock()
_LAST_SAMPLE_TS = 0.0
_BEST_SHARE_DIFF = 0.0
SAMPLE_INTERVAL_S = 1.5


def fmt_diff(val):
    if val is None:
        return "—"
    try:
        v = float(val)
        if v >= 1e12:
            return f"{v/1e12:.2f}T"
        if v >= 1e9:
            return f"{v/1e9:.2f}G"
        if v >= 1e6:
            return f"{v/1e6:.2f}M"
        if v >= 1e3:
            return f"{v/1e3:.2f}K"
        return f"{v:.1f}" if (v % 1 != 0) else f"{int(v)}"
    except Exception:
        return str(val)


def fetch_api():
    with urllib.request.urlopen(API, timeout=3) as r:
        return json.load(r)


def patch_fan(board, payload):
    """Forward a fan-control change to the miner's PATCH endpoint.

    `payload` is {auto, target_c, min_percent, percent}; the miner keeps
    any field left unset. Returns (ok, detail)."""
    if not board:
        return False, "no board connected"
    url = f"{API_ROOT}/boards/{urllib.parse.quote(board)}/fan"
    body = json.dumps(payload).encode()
    req = urllib.request.Request(
        url, data=body, method="PATCH",
        headers={"Content-Type": "application/json"},
    )
    try:
        with urllib.request.urlopen(req, timeout=12) as r:
            return True, r.status
    except Exception as e:
        return False, str(e)


def patch_tuning(board, payload):
    """Forward a frequency/voltage change to the miner's tuning endpoint.

    `payload` is {frequency_mhz?, core_voltage_mv?}; the miner clamps each
    to a safe range. A live frequency ramp can take a few seconds."""
    if not board:
        return False, "no board connected"
    url = f"{API_ROOT}/boards/{urllib.parse.quote(board)}/tuning"
    req = urllib.request.Request(
        url, data=json.dumps(payload).encode(), method="PATCH",
        headers={"Content-Type": "application/json"},
    )
    try:
        with urllib.request.urlopen(req, timeout=20) as r:
            return True, r.status
    except Exception as e:
        return False, str(e)


def fetch_psu(board):
    """Fetch a board's PSU/cooling envelope from mujina-minerd."""
    if not board:
        return 400, json.dumps({"error": "board required"}).encode()
    url = f"{API_ROOT}/boards/{urllib.parse.quote(board)}/psu"
    try:
        with urllib.request.urlopen(url, timeout=4) as r:
            return r.status, r.read()
    except urllib.error.HTTPError as e:
        return e.code, e.read()
    except Exception as e:
        return 502, json.dumps({"error": str(e)}).encode()


def patch_psu(board, payload):
    """Forward a PSU/cooling configuration patch to mujina-minerd."""
    if not board:
        return 400, json.dumps({"error": "board required"}).encode()
    url = f"{API_ROOT}/boards/{urllib.parse.quote(board)}/psu"
    req = urllib.request.Request(
        url, data=json.dumps(payload).encode(), method="PATCH",
        headers={"Content-Type": "application/json"},
    )
    try:
        with urllib.request.urlopen(req, timeout=8) as r:
            return r.status, r.read()
    except urllib.error.HTTPError as e:
        return e.code, e.read()
    except Exception as e:
        return 502, json.dumps({"error": str(e)}).encode()


HERE = os.path.dirname(os.path.abspath(__file__))
AUTOTUNE_PATH = os.path.join(HERE, "mujina-autotune.json")
_AUTOTUNE_LOCK = threading.Lock()


def load_autotune_store():
    """Load autotune calibration history from disk with lock protection."""
    if not os.path.exists(AUTOTUNE_PATH):
        return {}
    with _AUTOTUNE_LOCK:
        try:
            with open(AUTOTUNE_PATH, "r", encoding="utf-8") as f:
                return json.load(f)
        except Exception:
            return {}


def save_autotune_store(store):
    """Save autotune calibration history atomically with thread safety."""
    with _AUTOTUNE_LOCK:
        tmp_path = AUTOTUNE_PATH + ".tmp"
        try:
            with open(tmp_path, "w", encoding="utf-8") as f:
                json.dump(store, f, indent=2)
            os.replace(tmp_path, AUTOTUNE_PATH)
        except Exception:
            if os.path.exists(tmp_path):
                try:
                    os.remove(tmp_path)
                except Exception:
                    pass


def fetch_autotune(board):
    """Read a board's auto-tune status (state, phase, best, activity log).
    
    Persists best-known calibration points to disk (mujina-autotune.json).
    """
    if not board:
        return None
    url = f"{API_ROOT}/boards/{urllib.parse.quote(board)}/autotune"
    try:
        with urllib.request.urlopen(url, timeout=3) as r:
            data = json.load(r)
            if data and data.get("best"):
                store = load_autotune_store()
                store[board] = {
                    "best": data["best"],
                    "profile": data.get("profile"),
                    "target": data.get("target"),
                    "efficiency_j_th": data.get("efficiency_j_th"),
                    "updated_at": time.time(),
                }
                save_autotune_store(store)
            return data
    except Exception:
        store = load_autotune_store()
        return store.get(board)


def clean_target(target):
    """Return a sanitized {axis, value} target, or None if it is invalid."""
    if not isinstance(target, dict) or target.get("axis") not in ("power", "hashrate"):
        return None
    value = target.get("value")
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return None
    value = float(value)
    if not math.isfinite(value) or value <= 0:
        return None
    return {"axis": target["axis"], "value": value}


def patch_autotune(board, payload):
    """Enable/disable auto-tuning and set the profile/target. `payload` is
    {enabled, profile?, target?}."""
    if not board:
        return False, "no board connected"
    url = f"{API_ROOT}/boards/{urllib.parse.quote(board)}/autotune"

    target = payload.get("target")
    if target is not None:
        target = clean_target(target)
        if target is None:
            return False, "target must be {axis: 'power'|'hashrate', value: number > 0}"

    # Ensure required enabled flag for Rust API contract
    enabled = payload.get("enabled")
    if enabled is None:
        prof = payload.get("profile")
        enabled = target is not None or (prof is not None and prof != "off")

    clean_body = {"enabled": bool(enabled)}
    prof = payload.get("profile")
    # A target and a profile are mutually exclusive; the target wins (the
    # daemon applies the same rule).
    if enabled and target is not None:
        clean_body["target"] = target
    elif enabled and prof and prof != "off":
        clean_body["profile"] = prof

    req = urllib.request.Request(
        url, data=json.dumps(clean_body).encode(), method="PATCH",
        headers={"Content-Type": "application/json"},
    )
    try:
        with urllib.request.urlopen(req, timeout=8) as r:
            store = load_autotune_store()
            bstore = store.setdefault(board, {})
            bstore["enabled"] = bool(clean_body["enabled"])
            if clean_body.get("profile"):
                bstore["profile"] = clean_body["profile"]
                bstore.pop("target", None)
            if clean_body.get("target"):
                bstore["target"] = clean_body["target"]
                bstore.pop("profile", None)
            bstore["updated_at"] = time.time()
            save_autotune_store(store)
            return True, r.status
    except urllib.error.HTTPError as e:
        try:
            detail = e.read().decode(errors="replace").strip()
        except Exception:
            detail = ""
        return False, detail or str(e)
    except Exception as e:
        return False, str(e)


def fetch_settings():
    """Read the miner's name and pool settings.

    The password is never returned by the API -- only a `password_set`
    flag -- so the dashboard shows a placeholder rather than a real value."""
    try:
        with urllib.request.urlopen(API_ROOT + "/settings", timeout=3) as r:
            return json.load(r)
    except Exception:
        return None


def patch_settings(payload):
    """Save the miner name and/or pool settings.

    These are read by the daemon only at startup, so the response's
    `restart_required` is what the UI reports back -- not a claim that the
    change is already live. Returns (ok, detail)."""
    req = urllib.request.Request(
        API_ROOT + "/settings", data=json.dumps(payload).encode(), method="PATCH",
        headers={"Content-Type": "application/json"},
    )
    try:
        with urllib.request.urlopen(req, timeout=8) as r:
            return True, json.load(r)
    except urllib.error.HTTPError as e:
        # The miner rejects a bad pool URL with a plain-text reason. Without
        # reading the body all the user sees is "HTTP Error 400".
        try:
            detail = e.read().decode(errors="replace").strip()
        except Exception:
            detail = ""
        return False, detail or str(e)
    except Exception as e:
        return False, str(e)


HERE = os.path.dirname(os.path.abspath(__file__))


def restart_miner():
    """Stop the daemon gracefully, then start it again.

    Returns (ok, detail)."""
    is_windows = os.name == "nt"

    def run(script, timeout):
        with tempfile.TemporaryFile(mode="w+", encoding="utf-8",
                                    errors="replace") as out:
            if is_windows:
                cmd = ["powershell", "-NoProfile", "-ExecutionPolicy", "Bypass",
                       "-File", os.path.join(HERE, script)]
            else:
                cmd = ["bash", os.path.join(HERE, script)]
            
            proc = subprocess.run(
                cmd,
                stdin=subprocess.DEVNULL, stdout=out, stderr=out,
                timeout=timeout,
            )
            out.seek(0)
            return proc.returncode, out.read().strip()

    try:
        scripts = (
            ("stop-mujina.ps1", "start-mujina.ps1")
            if is_windows
            else ("stop-mujina.sh", "start-mujina.sh")
        )
        for script, label in zip(scripts, ("stop", "start")):
            code, output = run(script, 60)
            if code != 0:
                return False, f"{label} failed: {output[:300]}"
    except subprocess.TimeoutExpired:
        return False, "restart timed out"
    except Exception as e:
        return False, str(e)

    # Don't report success until the API answers: start-mujina.ps1 returns as
    # soon as the process is spawned, well before it is serving.
    #
    # This is "the daemon is up", not "the boards are back" -- the API binds
    # about ten seconds before USB enumeration finishes. Waiting for boards
    # would mean guessing how many should appear, and a genuinely absent
    # board would look like a failed restart. The caller says so rather than
    # claiming more than was checked.
    for _ in range(30):
        try:
            with urllib.request.urlopen(API_ROOT + "/health", timeout=2):
                return True, "daemon up — boards re-enumerating"
        except Exception:
            time.sleep(1)
    return False, "miner did not come back within 30s"


def _pick(items, key, field, default=None):
    for it in items or []:
        if it.get("name") == key:
            return it.get(field, default)
    return default


def _board_hashrate_hs(board, all_boards, miner_hashrate_hs):
    """Per-board hashrate, by the first rule below that applies.

    1. Real per-thread data, once Mujina populates BoardTelemetry.threads
       with actual hashrates. Exact; supersedes everything else.
    2. Exactly one board reports thread_count > 0. Every other board has
       no hash threads at all, so it contributes exactly zero and the
       miner-wide aggregate belongs entirely to the one that does. This
       is attribution by elimination, not a guess.
    3. Exactly one board, period -- the aggregate is trivially its own.
    4. Otherwise None. Several boards are hashing and, without per-thread
       data, splitting the aggregate between them would be fabrication.

    Rule 2 deliberately declines as soon as a second board starts hashing
    (a CPU board alongside the Bitaxe today, the NerdQAxe++ once
    multi-chip chain support lands). At that point rule 1 is the only
    honest answer and per-thread accounting has to be built.

    thread_count is absent on daemons older than the field. It reads as 0
    for every board there, so rule 2 never fires and behaviour falls back
    to rules 3 and 4 exactly as before.
    """
    threads = board.get("threads") or []
    if threads:
        return sum(t.get("hashrate") or 0 for t in threads)

    hashing = [b for b in all_boards if (b.get("thread_count") or 0) > 0]
    if len(hashing) == 1:
        # Zero, not None, for the idle boards: "this board is hashing
        # nothing" is a known fact here, and recording it keeps their
        # history charts drawing a real flat line instead of staying blank.
        return miner_hashrate_hs if hashing[0] is board else 0

    if len(all_boards) == 1:
        return miner_hashrate_hs
    return None


def _extract_board(board, all_boards, miner_hashrate_hs, record):
    name = board.get("name")
    fans = board.get("fans") or []
    temps = board.get("temperatures") or []
    powers = board.get("powers") or []
    fan0 = fans[0] if fans else {}

    bhr_hs = _board_hashrate_hs(board, all_boards, miner_hashrate_hs)
    bhr_ghs = (bhr_hs / 1e9) if bhr_hs is not None else None
    core_w = _pick(powers, "core", "power_w")

    with _HIST_LOCK:
        hist = _BOARD_HISTORY.setdefault(name, [])
        if record and bhr_ghs is not None:
            hist.append(round(bhr_ghs, 2))
            del hist[:-120]
        series = list(hist)

    return {
        "board_name": name,
        "model": board.get("model") or "Mujina board",
        "serial": board.get("serial"),
        "hashrate_ghs": round(bhr_ghs, 2) if bhr_ghs is not None else None,
        "hashrate_ths": round(bhr_ghs / 1000, 3) if bhr_ghs is not None else None,
        "series": series,
        "freq_mhz": board.get("frequency_mhz"),
        "core_v": _pick(powers, "core", "voltage_v"),
        "core_w": core_w,
        "core_a": _pick(powers, "core", "current_a"),
        "input_v": _pick(powers, "input", "voltage_v"),
        "input_w": _pick(powers, "input", "power_w"),
        "efficiency_jth": (
            round(core_w / (bhr_ghs / 1000), 2)
            if core_w and bhr_ghs and bhr_ghs > 0
            else None
        ),
        "asic_c": _pick(temps, "asic", "temperature_c"),
        "vr_c": _pick(temps, "vr", "temperature_c"),
        "temperatures": temps,
        # Per-ASIC breakdown, flattened across the board's threads. Only
        # chains whose silicon identifies the chip that found each nonce
        # report this, so single-chip boards give an empty list and the UI
        # shows nothing rather than a pointless one-row table.
        "chips": [
            {
                "index": c.get("index"),
                "ghs": round((c.get("hashrate") or 0) / 1e9, 2),
                "temp_c": c.get("temperature_c") or c.get("temp_c"),
                "spd_dh": c.get("spd_dh"),
            }
            for t in (board.get("threads") or [])
            for c in (t.get("chips") or [])
        ],
        "fans": [
            {
                "name": f.get("name"),
                "rpm": f.get("rpm"),
                "percent": f.get("percent"),
                "target_percent": f.get("target_percent"),
            }
            for f in fans
        ],
        "fan_rpm": fan0.get("rpm"),
        "fan_pct": fan0.get("percent"),
        "fan_target_pct": fan0.get("target_percent"),
        "fan_auto": fan0.get("auto"),
        "fan_target_c": fan0.get("target_c"),
        "fan_min_pct": fan0.get("min_percent"),
        "autotune": fetch_autotune(name),
    }


def read_state():
    global _LAST_SAMPLE_TS, _BEST_SHARE_DIFF
    try:
        m = fetch_api()
    except Exception as e:
        return {"ok": False, "reason": f"miner API unavailable ({e})"}

    boards_raw = m.get("boards") or []
    src = (m.get("sources") or [None])[0]

    hr_hs = m.get("hashrate") or 0
    hr_ghs = hr_hs / 1e9

    if _BEST_SHARE_DIFF == 0.0:
        store = load_autotune_store()
        _BEST_SHARE_DIFF = float(store.get("_global", {}).get("best_share_diff", 0.0))

    best_diff_raw = (
        m.get("best_share")
        or m.get("best_diff")
        or m.get("highest_difficulty")
        or (src or {}).get("best_share")
        or (src or {}).get("highest_difficulty")
    )
    if best_diff_raw is not None:
        try:
            val = float(best_diff_raw)
            if val > _BEST_SHARE_DIFF:
                _BEST_SHARE_DIFF = val
                store = load_autotune_store()
                store.setdefault("_global", {})["best_share_diff"] = _BEST_SHARE_DIFF
                save_autotune_store(store)
        except Exception:
            pass

    display_diff = _BEST_SHARE_DIFF

    now = time.monotonic()
    with _HIST_LOCK:
        record = (now - _LAST_SAMPLE_TS) >= SAMPLE_INTERVAL_S
        if record:
            _LAST_SAMPLE_TS = now
        if record and hr_ghs > 0:
            _FLEET_HISTORY.append(round(hr_ghs, 2))
            del _FLEET_HISTORY[:-120]
        fleet_series = list(_FLEET_HISTORY)

    boards_out = [_extract_board(b, boards_raw, hr_hs, record) for b in boards_raw]
    if record:
        present_names = {b.get("name") for b in boards_raw if b.get("name")}
        with _HIST_LOCK:
            for bname, bhist in _BOARD_HISTORY.items():
                if bname not in present_names:
                    bhist.append(0.0)
                    del bhist[:-120]

    def avg(vals):
        vals = [v for v in vals if v is not None]
        return (sum(vals) / len(vals)) if vals else None

    total_power = sum(b["core_w"] for b in boards_out if b["core_w"] is not None)
    have_power = any(b["core_w"] is not None for b in boards_out)

    fleet = {
        "hashrate_ghs": round(hr_ghs, 2),
        "hashrate_ths": round(hr_ghs / 1000, 3),
        "boards_online": len(boards_out),
        "avg_freq_mhz": avg([b["freq_mhz"] for b in boards_out]),
        "avg_core_v": avg([b["core_v"] for b in boards_out]),
        "avg_asic_c": avg([b["asic_c"] for b in boards_out]),
        "avg_vr_c": avg([b["vr_c"] for b in boards_out]),
        "total_power_w": round(total_power, 1) if have_power else None,
        "efficiency_jth": (
            round(total_power / (hr_ghs / 1000), 2)
            if have_power and hr_ghs > 0
            else None
        ),
        "avg_fan_rpm": avg([b["fan_rpm"] for b in boards_out]),
        "series": fleet_series,
    }

    return {
        "ok": True,
        "boards": boards_out,
        "fleet": fleet,
        "shares": m.get("shares_submitted"),
        "best_diff": fmt_diff(display_diff),
        "uptime": fmt_uptime(m.get("uptime_secs")),
        "paused": m.get("paused"),
        "html_path": os.path.abspath(HTML_PATH),
        # The name the daemon is actually running under. A rename saved but
        # not yet restarted into deliberately does not show up here.
        "miner_name": m.get("name"),
        "pool_name": (src or {}).get("name"),
        "pool_url": (src or {}).get("url"),
        "difficulty": fmt_diff((src or {}).get("difficulty")),
    }


def fmt_uptime(secs):
    if secs is None:
        return None
    secs = int(secs)
    d, secs = divmod(secs, 86400)
    h, secs = divmod(secs, 3600)
    mi, s = divmod(secs, 60)
    if d:
        return f"{d}d {h}h {mi}m"
    if h:
        return f"{h}h {mi}m"
    return f"{mi}m {s}s"


HTML_PATH = os.path.join(HERE, "dashboard.html")


def load_page_html():
    """Read the dashboard UI dynamically from disk on every request.

    This enables instant live reloading on browser refresh without
    restarting the Python server or miner process.
    """
    try:
        with open(HTML_PATH, "r", encoding="utf-8") as f:
            return f.read()
    except Exception as e:
        return f"<h1>Error loading dashboard.html</h1><p>{e}</p>"


def read_logs(offset):
    r"""Read new log entries from D:\mujina-run\mujina.log since client's last offset.
    Returns (new_offset, lines_list)."""
    candidates = [
        r"D:\mujina-run\mujina.log",
        os.path.join(HERE, "mujina.log"),
    ]
    log_path = next((c for c in candidates if os.path.exists(c)), None)
    if not log_path:
        return 0, []

    try:
        file_size = os.path.getsize(log_path)
        lines = []
        new_offset = file_size

        with open(log_path, "r", encoding="utf-8", errors="replace") as f:
            if offset == 0:
                # Initial request: read the last 100 lines or last 15,000 bytes
                read_bytes = min(15000, file_size)
                if read_bytes > 0:
                    f.seek(file_size - read_bytes)
                    content = f.read()
                    # Split by newline and drop the first partial line
                    split_lines = content.splitlines()
                    if len(split_lines) > 1:
                        lines = split_lines[1:]
                    else:
                        lines = split_lines
            else:
                if offset < file_size:
                    f.seek(offset)
                    content = f.read()
                    lines = content.splitlines()
                elif offset > file_size:
                    # Log rolled over or was truncated; start from beginning
                    f.seek(0)
                    content = f.read()
                    lines = content.splitlines()

        return new_offset, lines
    except Exception:
        return offset, []


class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def _send(self, code, body, ctype="application/json"):
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        # Nothing here is ever cacheable. Reading dashboard.html dynamically
        # means UI changes take effect on browser refresh (F5) immediately.
        self.send_header("Cache-Control", "no-store, must-revalidate")
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path.startswith("/data"):
            self._send(200, json.dumps(read_state()).encode())
        elif self.path.startswith("/api/v0/system"):
            # Synthesize host-mode system document from connected miner state
            state = read_state() or {}
            boards = state.get("boards", [])
            board_caps = []
            for b in boards:
                b_name = b.get("board_name") or "default"
                board_caps.append({
                    "name": b_name,
                    "model": b.get("model") or "Bitaxe / NerdQAxe",
                    "chips": len(b.get("chips") or []),
                    "caps": {
                        "fan": "board",
                        "fan_curve": False,
                        "manual_tuning": f"/api/v0/boards/{b_name}/tuning",
                        "tuner": f"/api/v0/boards/{b_name}/autotune",
                        "temps": ["asic", "vr"]
                    }
                })
            dev_model = "Windows Host"
            if boards and boards[0].get("model"):
                dev_model = f"Host ({boards[0]['model']})"
            self._send(200, json.dumps({
                "api": 1,
                "mode": "host",
                "platform": "windows-x86_64",
                "device": {
                    "model": dev_model,
                    "can_reboot": False,
                    "can_restart_miner": True
                },
                "firmware": {
                    "name": "mujina-host",
                    "version": "0.1.0"
                },
                "power": {
                    "shared_rail": False
                },
                "pool": {
                    "apply": "restart"
                },
                "boards": board_caps
            }).encode())
        elif self.path.startswith("/api/v0/pool"):
            s = fetch_settings() or {}
            pool = s.get("pool") or {"url": "", "user": "", "password_set": False}
            self._send(200, json.dumps(pool).encode())
        elif "/autotune" in self.path:
            board = None
            if "/boards/" in self.path:
                try:
                    board = urllib.parse.unquote(self.path.split("/boards/")[1].split("/")[0])
                except Exception:
                    board = None
            if not board:
                parsed = urllib.parse.urlparse(self.path)
                query = urllib.parse.parse_qs(parsed.query)
                board = query.get("board", [None])[0]
            if not board:
                state = read_state() or {}
                boards = state.get("boards", [])
                if boards:
                    board = boards[0].get("board_name")
            data = fetch_autotune(board) if board else None
            if data is not None:
                self._send(200, json.dumps(data).encode())
            else:
                self._send(404, json.dumps({"error": f"autotune not found for board {board}"}).encode())
        elif self.path.startswith("/minersettings"):
            self._send(200, json.dumps(fetch_settings() or {}).encode())
        elif self.path.startswith("/api/v0/boards/") and self.path.split("?")[0].endswith("/psu"):
            clean = self.path.split("?")[0]
            board = urllib.parse.unquote(clean.split("/boards/")[1].split("/")[0])
            status, body = fetch_psu(board)
            self._send(status, body)
        elif self.path.startswith("/nano3s-detail") or self.path.startswith("/api/v0/"):
            self._send(404, json.dumps({"error": "endpoint not available on host proxy"}).encode())
        elif self.path.startswith("/logs"):
            parsed = urllib.parse.urlparse(self.path)
            query = urllib.parse.parse_qs(parsed.query)
            try:
                offset = int(query.get("offset", [0])[0])
            except ValueError:
                offset = 0

            try:
                new_offset, lines = read_logs(offset)
                self._send(200, json.dumps({
                    "offset": new_offset,
                    "lines": lines
                }).encode())
            except Exception as e:
                self._send(500, json.dumps({"error": str(e)}).encode())
        elif self.path.startswith("/gradient.png") or self.path == "/gradient.png":
            img_path = os.path.join(HERE, "gradient.png")
            if os.path.exists(img_path):
                try:
                    with open(img_path, "rb") as f:
                        self._send(200, f.read(), "image/png")
                except Exception as e:
                    self._send(500, f"Error: {e}".encode(), "text/plain")
            else:
                self._send(404, b"Not found", "text/plain")
        else:
            self._send(200, load_page_html().encode(), "text/html; charset=utf-8")

    def do_PATCH(self):
        self.do_POST()

    def do_POST(self):
        clean_path = self.path.split("?")[0]
        if not (clean_path.startswith("/settings") or clean_path.startswith("/tuning")
                or clean_path.startswith("/autotune")
                or clean_path.startswith("/minersettings")
                or clean_path.startswith("/restart")
                or clean_path.startswith("/api/v0/restart")
                or clean_path.startswith("/api/v0/pool")
                or clean_path.startswith("/api/v0/boards/")):
            self._send(404, b'{"ok":false}')
            return
        try:
            n = int(self.headers.get("Content-Length", 0))
            req = json.loads(self.rfile.read(n) or b"{}")
        except Exception as e:
            self._send(400, json.dumps({"ok": False, "reason": str(e)}).encode())
            return

        if clean_path.startswith("/restart") or clean_path.startswith("/api/v0/restart"):
            ok, detail = restart_miner()
            self._send(200 if ok else 502,
                       json.dumps({"ok": ok, "detail": detail}).encode())
            return

        if clean_path.startswith("/api/v0/pool"):
            cur = ((fetch_settings() or {}).get("pool")) or {}
            pool_patch = {
                "url": req.get("url", cur.get("url", "")),
                "user": req.get("user", cur.get("user", "")),
            }
            if req.get("password"):
                pool_patch["password"] = req["password"]
            ok, detail = patch_settings({"pool": pool_patch})
            if ok:
                new_pool = (detail or {}).get("pool") or pool_patch
                self._send(200, json.dumps(new_pool).encode())
            else:
                code = 400 if ("url" in str(detail).lower() or "user" in str(detail).lower() or "400" in str(detail)) else 502
                self._send(code, json.dumps({"ok": False, "detail": detail}).encode())
            return

        # Miner-wide, so it names no board and is handled before the
        # board_name requirement below.
        if clean_path.startswith("/minersettings"):
            ok, detail = patch_settings(req)
            body = {"ok": ok}
            if ok:
                body["settings"] = detail
            else:
                body["detail"] = detail
            self._send(200 if ok else 502, json.dumps(body).encode())
            return

        # Extract board name either from URL (/api/v0/boards/<name>/...) or from JSON body
        board = req.get("board_name")
        action = None
        if "/boards/" in clean_path:
            parts = clean_path.split("/boards/")[1].split("/")
            board = urllib.parse.unquote(parts[0])
            if len(parts) > 1:
                action = parts[1]

        if not board:
            state = read_state() or {}
            boards = state.get("boards", [])
            if len(boards) == 1:
                board = boards[0].get("board_name")

        if not board:
            self._send(400, json.dumps({"ok": False, "reason": "board_name required"}).encode())
            return

        if action == "autotune" or clean_path.startswith("/autotune"):
            ok, detail = patch_autotune(board, req)
        elif action == "psu":
            status, body = patch_psu(board, req)
            self._send(status, body)
            return
        elif action == "tuning" or clean_path.startswith("/tuning"):
            payload = {}
            for k in ("frequency_mhz", "core_voltage_mv"):
                if req.get(k) is not None:
                    payload[k] = req[k]
            ok, detail = patch_tuning(board, payload)
        elif action == "fan" or clean_path.startswith("/settings"):
            is_auto = req.get("auto")
            if is_auto is None and "mode" in req:
                is_auto = (req["mode"] == "auto")
            payload = {"auto": bool(is_auto)}
            pct = req.get("percent")
            if pct is None:
                pct = req.get("manual_duty_percent")
            if pct is not None:
                payload["percent"] = pct
            for k in ("target_c", "min_percent"):
                if req.get(k) is not None:
                    payload[k] = req[k]
            ok, detail = patch_fan(board, payload)
        elif action == "pause":
            try:
                p_req = urllib.request.Request(
                    API, data=json.dumps({"paused": bool(req.get("paused"))}).encode(),
                    method="PATCH", headers={"Content-Type": "application/json"},
                )
                with urllib.request.urlopen(p_req, timeout=8) as r:
                    ok, detail = True, r.status
            except Exception as e:
                ok, detail = False, str(e)
        else:
            self._send(404, b'{"ok":false,"reason":"unknown action"}')
            return

        code = 200 if ok else 502
        self._send(code, json.dumps({"ok": ok, "detail": detail}).encode())


class Srv(socketserver.ThreadingTCPServer):
    daemon_threads = True
    allow_reuse_address = True

if __name__ == "__main__":
    with Srv(("0.0.0.0", PORT), H) as httpd:
        print(f"dashboard on http://0.0.0.0:{PORT}  (source: {API})")
        httpd.serve_forever()
