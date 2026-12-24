#!/usr/bin/env python3
"""End-to-end Chrome CDP benchmark comparing Python (zendriver) vs Rust (native CDP).

Runs both implementations against an identical local loopback mock TixCraft site
(`http://tixcraft.com.localhost:<port>/...`), never touching any real ticketing site.
Measures objective server-side stage timestamps and process startup/total latency.
"""

import argparse
import http.server
import json
import os
import pathlib
import socketserver
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from typing import Dict, List, Optional


REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]


def build_mock_pages() -> Dict[str, str]:
    detail_html = """<!DOCTYPE html>
<html lang="zh-TW">
<head><meta charset="utf-8"><title>Bench Event Detail</title></head>
<body>
  <h1>2026 Tickets Hunter Benchmark Concert</h1>
  <div class="buy-section">
    <a class="btn btn-primary" href="/activity/game/26_bench">立即購票</a>
  </div>
</body>
</html>"""

    # 30 show dates: mix of sold-out, excluded, non-matching, and target date at row #22
    game_rows = []
    for i in range(1, 31):
        if i == 22:
            game_rows.append(
                '<tr>'
                '<td>2026/08/15 (六) 19:30</td>'
                '<td>台北大巨蛋 旗艦場</td>'
                '<td>台北大巨蛋</td>'
                '<td><button type="button" data-href="/ticket/area/26_bench/99901">立即訂購</button></td>'
                '</tr>'
            )
        elif i % 4 == 0:
            game_rows.append(
                f'<tr>'
                f'<td>2026/08/{i:02d} (日) 19:30</td>'
                f'<td>巡迴場次 #{i}</td>'
                f'<td>台北小巨蛋</td>'
                f'<td>已售完</td>'
                f'</tr>'
            )
        elif i % 7 == 0:
            game_rows.append(
                f'<tr>'
                f'<td>2026/08/{i:02d} (五) 19:30</td>'
                f'<td>身障愛心場次 #{i}</td>'
                f'<td>台北小巨蛋</td>'
                f'<td><button type="button" data-href="/ticket/area/26_bench/88{i:03d}">立即訂購</button></td>'
                f'</tr>'
            )
        else:
            game_rows.append(
                f'<tr>'
                f'<td>2026/07/{i:02d} (三) 19:30</td>'
                f'<td>一般場次 #{i}</td>'
                f'<td>高雄巨蛋</td>'
                f'<td><button type="button" data-href="/ticket/area/26_bench/77{i:03d}">立即訂購</button></td>'
                f'</tr>'
            )

    game_html = f"""<!DOCTYPE html>
<html lang="zh-TW">
<head><meta charset="utf-8"><title>Bench Game List</title></head>
<body>
  <div id="gameList">
    <table>
      <tbody>
        {"".join(game_rows)}
      </tbody>
    </table>
  </div>
</body>
</html>"""

    # 120 seat areas: mix of sold-out, excluded, low remaining seats (1 seat), and target at #88
    area_items = []
    area_url_map = {}
    for i in range(1, 121):
        aid = f"group_{i}"
        if i == 88:
            area_items.append(
                f'<li><a id="{aid}" href="javascript:void(0)">'
                f'特A區 5,800 <font color="#FF0000">熱賣中</font></a></li>'
            )
            area_url_map[aid] = "/ticket/ticket/26_bench/99901/1/88"
        elif i == 40:
            # Matches keyword but only 1 seat left (must be skipped when ticket_number=2)
            area_items.append(
                f'<li><a id="{aid}" href="javascript:void(0)">'
                f'特A區 5,800 <font color="#FF0000">剩餘 1</font></a></li>'
            )
            area_url_map[aid] = "/ticket/ticket/26_bench/99901/1/40"
        elif i == 50:
            # Matches keyword but excluded (視線不完整)
            area_items.append(
                f'<li><a id="{aid}" href="javascript:void(0)">'
                f'特A區 5,800 視線不完整 <font color="#FF0000">熱賣中</font></a></li>'
            )
            area_url_map[aid] = "/ticket/ticket/26_bench/99901/1/50"
        elif i % 5 == 0:
            area_items.append(
                f'<li><font color="#999999">看台 {i} 區 2,800 已售完</font></li>'
            )
        else:
            area_items.append(
                f'<li><a id="{aid}" href="javascript:void(0)">'
                f'看台 {i} 區 3,200 <font color="#FF0000">剩餘 12</font></a></li>'
            )
            area_url_map[aid] = f"/ticket/ticket/26_bench/99901/1/{i}"

    area_html = f"""<!DOCTYPE html>
<html lang="zh-TW">
<head>
  <meta charset="utf-8">
  <title>Bench Area Select</title>
  <script>
    var areaUrlList = {json.dumps(area_url_map)};
  </script>
</head>
<body>
  <div class="zone area-list">
    <ul>
      {"".join(area_items)}
    </ul>
  </div>
</body>
</html>"""

    # No-CAPTCHA ticket page (tests full Stage 6 + Stage 9 + Stage 10 submit_without_captcha path)
    ticket_html = """<!DOCTYPE html>
<html lang="zh-TW">
<head><meta charset="utf-8"><title>Bench Ticket Quantity</title></head>
<body>
  <form id="form-ticket-ticket" method="POST" action="/ticket/checkout">
    <table>
      <tr>
        <td><h4>特A區 5,800 全票</h4></td>
        <td>
          <select id="TicketForm_ticketPrice_01" class="mobile-select" name="TicketForm[ticketPrice][01]">
            <option value="0" selected>0</option>
            <option value="1">1</option>
            <option value="2">2</option>
            <option value="3">3</option>
            <option value="4">4</option>
          </select>
        </td>
      </tr>
    </table>
    <label>
      <input type="checkbox" id="TicketForm_agree" name="TicketForm[agree]" value="1">
      我已閱讀並同意服務條款
    </label>
    <button type="submit" id="submit-btn">確認張數</button>
  </form>
</body>
</html>"""

    checkout_html = """<!DOCTYPE html>
<html lang="zh-TW">
<head><meta charset="utf-8"><title>Bench Checkout</title></head>
<body>
  <h1>Order Summary (Mock Checkout - Manual Payment)</h1>
  <p id="status">CHECKOUT_READY</p>
</body>
</html>"""

    return {
        "/activity/detail/26_bench": detail_html,
        "/activity/game/26_bench": game_html,
        "/ticket/area/26_bench/99901": area_html,
        "/ticket/ticket/26_bench/99901/1/88": ticket_html,
        "/ticket/checkout": checkout_html,
    }


class StageTracker:
    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.events: Dict[str, float] = {}
        self.checkout_event = threading.Event()
        self.post_body: str = ""

    def reset(self) -> None:
        with self.lock:
            self.events.clear()
            self.post_body = ""
            self.checkout_event.clear()

    def record(self, stage: str) -> None:
        now = time.perf_counter()
        with self.lock:
            if stage not in self.events:
                self.events[stage] = now
            if stage == "checkout":
                self.checkout_event.set()


class ThreadingHTTPServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    allow_reuse_address = True


def start_mock_server(tracker: StageTracker, pages: Dict[str, str]):
    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format, *args):
            return

        def _dispatch(self, is_post: bool = False):
            path = self.path.split("?", 1)[0]
            if is_post:
                length = int(self.headers.get("Content-Length", "0") or "0")
                if length > 0:
                    body = self.rfile.read(length).decode("utf-8", errors="replace")
                    with tracker.lock:
                        tracker.post_body = body
                if path == "/ticket/checkout":
                    tracker.record("checkout")
                    self.send_response(303)
                    self.send_header("Location", "/ticket/checkout")
                    self.end_headers()
                    return

            if path == "/activity/detail/26_bench":
                tracker.record("detail")
            elif path == "/activity/game/26_bench":
                tracker.record("game")
            elif path == "/ticket/area/26_bench/99901":
                tracker.record("area")
            elif path == "/ticket/ticket/26_bench/99901/1/88":
                tracker.record("ticket")
            elif path == "/ticket/checkout":
                tracker.record("checkout")

            body_html = pages.get(path)
            if body_html is None:
                self.send_response(404)
                self.end_headers()
                return
            payload = body_html.encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        def do_GET(self):
            self._dispatch(is_post=False)

        def do_POST(self):
            self._dispatch(is_post=True)

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    port = server.server_address[1]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, port


def read_vm_hwm_kb(pid: int) -> Optional[int]:
    try:
        with open(f"/proc/{pid}/status", "r", encoding="utf-8") as f:
            for line in f:
                if line.startswith("VmHWM:"):
                    parts = line.split()
                    if len(parts) >= 2:
                        return int(parts[1])
    except OSError:
        return None
    return None


def make_bench_config(homepage: str) -> dict:
    return {
        "homepage": homepage,
        "browser": "chrome",
        "language": "English",
        "ticket_number": 2,
        "refresh_datetime": "",
        "ocr_captcha": {
            "enable": False,
            "beta": True,
            "force_submit": True,
            "image_source": "canvas",
            "use_universal": False,
            "path": "assets/model/universal",
        },
        "webdriver_type": "nodriver",
        "date_auto_select": {
            "enable": True,
            "date_keyword": "\"2026/08/15\"",
            "mode": "from top to bottom",
        },
        "area_auto_select": {
            "enable": True,
            "mode": "from top to bottom",
            "area_keyword": "\"特A區 5,800\"",
        },
        "keyword_exclude": "\"輪椅\",\"身障\",\"身心\",\"障礙\",\"愛心\",\"Restricted View\",\"燈柱遮蔽\",\"視線不完整\"",
        "kktix": {
            "auto_press_next_step_button": True,
            "auto_fill_ticket_number": True,
            "max_dwell_time": 90,
        },
        "cityline": {},
        "tixcraft": {
            "pass_date_is_sold_out": True,
            "auto_reload_coming_soon_page": True,
            "allow_less_tickets": False,
        },
        "contact": {"real_name": "", "phone": "", "credit_card_prefix": ""},
        "accounts": {
            "tixcraft_sid": "",
            "ibonqware": "",
            "funone_session_cookie": "",
            "fansigo_cookie": "",
            "cpbl_cookie": "",
            "fansigo_account": "",
            "fansigo_password": "",
            "facebook_account": "",
            "kktix_account": "",
            "fami_account": "",
            "cityline_account": "",
            "urbtix_account": "",
            "hkticketing_account": "",
            "kham_account": "",
            "ticket_account": "",
            "udn_account": "",
            "cpbl_account": "",
            "ticketplus_account": "",
            "facebook_password": "",
            "kktix_password": "",
            "fami_password": "",
            "urbtix_password": "",
            "cityline_password": "",
            "hkticketing_password": "",
            "kham_password": "",
            "ticket_password": "",
            "udn_password": "",
            "cpbl_password": "",
            "ticketplus_password": "",
        },
        "advanced": {
            "play_sound": {"ticket": False, "order": False, "filename": "assets/sounds/ding-dong.wav"},
            "disable_adjacent_seat": False,
            "hide_some_image": False,
            "block_facebook_network": False,
            "headless": True,
            "verbose": False,
            "show_timestamp": False,
            "auto_guess_options": False,
            "user_guess_string": "",
            "discount_code": "",
            "server_port": 16888,
            "remote_url": "",
            "auto_reload_page_interval": 5,
            "auto_reload_page_interval_range": False,
            "auto_reload_page_interval_max": 0,
            "tixcraft_soft_block_delay": "",
            "reset_browser_interval": 0,
            "proxy_server_port": "",
            "window_size": "800,900",
            "idle_keyword": "",
            "resume_keyword": "",
            "idle_keyword_second": "",
            "resume_keyword_second": "",
            "discord_webhook_url": "",
            "discord_message": "",
            "telegram_bot_token": "",
            "telegram_chat_id": "",
            "telegram_message": "",
        },
        "date_auto_fallback": False,
        "area_auto_fallback": False,
    }


def run_single(
    impl: str,
    cmd: List[str],
    tracker: StageTracker,
    quit_file: pathlib.Path,
    timeout_sec: float = 30.0,
) -> dict:
    tracker.reset()
    if quit_file.exists():
        quit_file.unlink()

    t_spawn = time.perf_counter()
    proc = subprocess.Popen(
        cmd,
        cwd=str(REPO_ROOT),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )

    peak_kb = None
    ok = False
    deadline = t_spawn + timeout_sec
    while time.perf_counter() < deadline:
        if tracker.checkout_event.wait(timeout=0.02):
            ok = True
            peak_kb = read_vm_hwm_kb(proc.pid)
            break
        if proc.poll() is not None:
            break

    # Signal clean shutdown via quit file
    quit_file.parent.mkdir(parents=True, exist_ok=True)
    quit_file.write_text("", encoding="utf-8")
    try:
        stdout, stderr = proc.communicate(timeout=6.0)
    except subprocess.TimeoutExpired:
        proc.terminate()
        try:
            stdout, stderr = proc.communicate(timeout=3.0)
        except subprocess.TimeoutExpired:
            proc.kill()
            stdout, stderr = proc.communicate()

    if quit_file.exists():
        try:
            quit_file.unlink()
        except OSError:
            pass

    with tracker.lock:
        ev = dict(tracker.events)
        post_body = tracker.post_body

    if not ok:
        raise RuntimeError(
            f"[{impl}] Failed to reach checkout within {timeout_sec}s. "
            f"Stages reached: {list(ev.keys())}\nSTDOUT:\n{stdout}\nSTDERR:\n{stderr}"
        )

    # Verify form actually submitted ticket count=2 and agree=1
    assert "TicketForm%5BticketPrice%5D%5B01%5D=2" in post_body, f"Unexpected POST body: {post_body}"
    assert "TicketForm%5Bagree%5D=1" in post_body, f"Agreement not checked in POST body: {post_body}"

    return {
        "impl": impl,
        "startup_to_detail_ms": (ev["detail"] - t_spawn) * 1000.0,
        "cdp_workflow_ms": (ev["checkout"] - ev["detail"]) * 1000.0,
        "active_stages_4_to_11_ms": (ev["checkout"] - ev["game"]) * 1000.0,
        "total_e2e_ms": (ev["checkout"] - t_spawn) * 1000.0,
        "stage_detail_to_game_ms": (ev["game"] - ev["detail"]) * 1000.0,
        "stage_game_to_area_ms": (ev["area"] - ev["game"]) * 1000.0,
        "stage_area_to_ticket_ms": (ev["ticket"] - ev["area"]) * 1000.0,
        "stage_ticket_to_checkout_ms": (ev["checkout"] - ev["ticket"]) * 1000.0,
        "bot_peak_rss_mb": (peak_kb / 1024.0) if peak_kb else None,
    }


def summarize(results: List[dict]) -> dict:
    keys = [
        "total_e2e_ms",
        "startup_to_detail_ms",
        "cdp_workflow_ms",
        "active_stages_4_to_11_ms",
        "stage_detail_to_game_ms",
        "stage_game_to_area_ms",
        "stage_area_to_ticket_ms",
        "stage_ticket_to_checkout_ms",
    ]
    out = {}
    for k in keys:
        vals = [r[k] for r in results]
        out[k] = {
            "mean": round(statistics.mean(vals), 2),
            "median": round(statistics.median(vals), 2),
            "min": round(min(vals), 2),
            "max": round(max(vals), 2),
        }
    rss_vals = [r["bot_peak_rss_mb"] for r in results if r["bot_peak_rss_mb"] is not None]
    out["bot_peak_rss_mb"] = round(statistics.mean(rss_vals), 2) if rss_vals else None
    return out


def main() -> int:
    parser = argparse.ArgumentParser(description="Benchmark Python vs Rust Chrome CDP end-to-end")
    parser.add_argument("--runs", type=int, default=5, help="Number of runs per implementation")
    parser.add_argument(
        "--python",
        default="/home/antigravity/.venv_bench/bin/python",
        help="Python interpreter with zendriver installed",
    )
    parser.add_argument(
        "--rust-bin",
        default=str(REPO_ROOT / "rust" / "target" / "release" / "tickets-hunter"),
        help="Path to compiled Rust tickets-hunter release binary",
    )
    parser.add_argument("--json-out", default="", help="Optional path to save raw JSON results")
    args = parser.parse_args()

    pages = build_mock_pages()
    tracker = StageTracker()
    server, port = start_mock_server(tracker, pages)
    homepage = f"http://tixcraft.com.localhost:{port}/activity/detail/26_bench"

    py_results: List[dict] = []
    rs_results: List[dict] = []

    with tempfile.TemporaryDirectory(prefix="th_bench_") as tmpdir:
        tmp = pathlib.Path(tmpdir)
        cfg_path = tmp / "bench_cfg.json"
        cfg_path.write_text(json.dumps(make_bench_config(homepage), indent=2), encoding="utf-8")

        py_instance = "bench_py"
        rs_instance = "bench_rs"
        py_quit = REPO_ROOT / "src" / "instances" / py_instance / "MAXBOT_INT28_QUIT.txt"
        rs_quit = tmp / "instances" / rs_instance / "MAXBOT_INT28_QUIT.txt"

        py_cmd = [
            args.python,
            str(REPO_ROOT / "src" / "nodriver_tixcraft.py"),
            "--input",
            str(cfg_path),
            "--instance",
            py_instance,
        ]
        rs_cmd = [
            args.rust_bin,
            "--input",
            str(cfg_path),
            "--instance",
            rs_instance,
            "--app-root",
            str(tmp),
            "--exit-on-checkout",
        ]

        print(f"Mock TixCraft server listening on {homepage}")
        print(f"Running {args.runs} alternating iterations per implementation...\n")

        for i in range(1, args.runs + 1):
            # Alternate order each iteration to avoid order bias
            order = [("python", py_cmd, py_quit), ("rust", rs_cmd, rs_quit)]
            if i % 2 == 0:
                order.reverse()
            for impl, cmd, qfile in order:
                res = run_single(impl, cmd, tracker, qfile)
                if impl == "python":
                    py_results.append(res)
                else:
                    rs_results.append(res)
                print(
                    f"Run {i}/{args.runs} [{impl:6s}] "
                    f"total={res['total_e2e_ms']:7.1f} ms | "
                    f"startup={res['startup_to_detail_ms']:7.1f} ms | "
                    f"cdp_flow={res['cdp_workflow_ms']:6.1f} ms | "
                    f"rss={res['bot_peak_rss_mb'] or 0:.1f} MB"
                )

    server.shutdown()

    py_sum = summarize(py_results)
    rs_sum = summarize(rs_results)

    print("\n=== Summary (Mean in ms; Median in parentheses) ===")
    metrics = [
        ("Total End-to-End (Launch -> Checkout)", "total_e2e_ms"),
        ("Startup + Chrome CDP Connect -> Detail", "startup_to_detail_ms"),
        ("Full Flow (Detail -> Checkout)", "cdp_workflow_ms"),
        ("Active CDP Stages 4-11 (Game -> Checkout)", "active_stages_4_to_11_ms"),
        ("  Stage 3->4 (Detail -> Game)", "stage_detail_to_game_ms"),
        ("  Stage 4->5 (Game -> Area)", "stage_game_to_area_ms"),
        ("  Stage 5->6 (Area -> Ticket)", "stage_area_to_ticket_ms"),
        ("  Stage 6->11 (Ticket -> Checkout)", "stage_ticket_to_checkout_ms"),
    ]
    print(f"{'Metric':<44} {'Python (ms)':>18} {'Rust (ms)':>18} {'Speedup':>10}")
    print("-" * 94)
    for label, key in metrics:
        p = py_sum[key]["mean"]
        pm = py_sum[key]["median"]
        r = rs_sum[key]["mean"]
        rm = rs_sum[key]["median"]
        speedup = p / r if r > 0 else 0.0
        p_str = f"{p:7.1f} ({pm:6.1f})"
        r_str = f"{r:7.1f} ({rm:6.1f})"
        print(f"{label:<44} {p_str:>18} {r_str:>18} {speedup:>9.2f}x")

    if py_sum["bot_peak_rss_mb"] and rs_sum["bot_peak_rss_mb"]:
        ratio = py_sum["bot_peak_rss_mb"] / rs_sum["bot_peak_rss_mb"]
        print(
            f"{'Bot Process Peak RSS (MB)':<42} "
            f"{py_sum['bot_peak_rss_mb']:>14.1f} "
            f"{rs_sum['bot_peak_rss_mb']:>14.1f} "
            f"{ratio:>9.2f}x less"
        )

    if args.json_out:
        payload = {
            "runs": args.runs,
            "python_runs": py_results,
            "rust_runs": rs_results,
            "python_summary": py_sum,
            "rust_summary": rs_sum,
        }
        pathlib.Path(args.json_out).write_text(json.dumps(payload, indent=2), encoding="utf-8")

    return 0


if __name__ == "__main__":
    sys.exit(main())
