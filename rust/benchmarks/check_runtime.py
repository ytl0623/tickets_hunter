"""Offline checks for the Rust dashboard and live Chrome resource rules."""

import argparse
import json
import os
import socket
import subprocess
import tempfile
import threading
import time
from collections import Counter
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.error import HTTPError
from urllib.request import ProxyHandler, Request, build_opener


def wait_for(condition, description, timeout=12):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if condition():
            return
        time.sleep(0.05)
    raise AssertionError(description)


def check(server, root):
    hits = Counter()
    poster = "/static.tixcraft.com/images/activity/cover.png"
    ordinary = "/map.jpg"

    class Page(BaseHTTPRequestHandler):
        def handle(self):
            # Chrome may close an unused preconnected socket during shutdown.
            try:
                super().handle()
            except ConnectionResetError:
                pass

        def log_message(self, *args):
            pass

        def do_GET(self):
            path = self.path.split("?")[0]
            hits[path] += 1
            self.send_response(200)
            self.send_header("Cache-Control", "no-store")
            self.send_header("Content-Type", "text/html" if path == "/" else "image/png")
            self.end_headers()
            if path == "/":
                self.wfile.write(b"""<script>
                    setInterval(() => {
                        for (const path of ['/map.jpg', '/static.tixcraft.com/images/activity/cover.png']) {
                            new Image().src = path + '?' + Date.now();
                        }
                    }, 100);
                </script>""")

    page = ThreadingHTTPServer(("127.0.0.1", 0), Page)
    threading.Thread(target=page.serve_forever, daemon=True).start()
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    opener = build_opener(ProxyHandler({}))

    def api(path, data=None):
        payload = None if data is None else json.dumps(data).encode()
        request = Request(f"http://127.0.0.1:{port}/{path}", data=payload)
        with opener.open(request, timeout=3) as response:
            assert "no-store" in response.headers["Cache-Control"]
            return json.load(response)

    def rows():
        return {row["id"]: row for row in api("instances")["instances"]}

    def ready():
        if proc.poll() is not None:
            raise AssertionError("settings server exited")
        try:
            return "version" in api("version")
        except OSError:
            return False

    stale = root / "instances" / "default-2"
    empty = stale.parent / "offline_ocr_test"
    saved = stale.parent / "saved"
    live = stale.parent / "live-2"
    for folder in (stale, empty, saved, live, root / "profiles"):
        folder.mkdir(parents=True)
    (root / "profiles/saved.json").write_text("{}")
    (saved / "MAXBOT_INT28_IDLE.txt").touch()
    (live / "heartbeat.txt").touch()
    (stale / "heartbeat.txt").touch()
    os.utime(stale / "heartbeat.txt", (1, 1))
    (stale / "MAXBOT_LAST_URL.txt").touch()
    proc = subprocess.Popen(
        [server, "--app-root", root, "--port", str(port)], cwd=root.parent,
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    try:
        wait_for(ready, "settings server startup")
        assert not stale.exists() and not empty.exists()
        assert (saved / "MAXBOT_INT28_IDLE.txt").exists()
        assert rows()["live-2"]["alive"]
        (live / "heartbeat.txt").unlink()
        live.rmdir()
        print("PASS: stale and empty directories removed, live and saved instances preserved")
        config = {
            "homepage": f"http://127.0.0.1:{page.server_port}/",
            "advanced": {"headless": True, "hide_some_image": True},
            "ocr_captcha": {"enable": False},
        }
        assert api("save", config)["ok"]
        assert api("load")["advanced"]["hide_some_image"]
        assert api("pause")["pause"] and api("stop")["stop"]
        assert api("run")["run"]
        wait_for(lambda: rows()["default"]["alive"], "default heartbeat")
        assert not rows()["default"]["paused"]
        wait_for(lambda: hits[ordinary] >= 4, "ordinary image should load")
        assert hits[poster] == 0, "activity poster should be blocked"
        config["advanced"]["hide_some_image"] = False
        assert api("save", config)["ok"]
        wait_for(lambda: hits[poster] >= 3, "live unblock")
        config["advanced"]["hide_some_image"] = True
        assert api("save", config)["ok"]
        time.sleep(0.6)
        before = hits.copy()
        wait_for(lambda: hits[ordinary] >= before[ordinary] + 4, "ordinary image after reload")
        assert hits[poster] == before[poster], "live re-block"
        print("PASS: initial image rules, live disable and re-enable")

        assert api("pause")["pause"]
        assert api("run?instance=default-2")["run"]
        wait_for(lambda: rows().get("default-2", {}).get("alive"), "duplicate heartbeat")
        assert rows()["default"]["paused"] and not rows()["default-2"]["paused"]
        assert api("pause?profile=default-2")["pause"]
        assert api("resume")["resume"]
        assert rows()["default-2"]["paused"] and not rows()["default"]["paused"]
        assert api("stop?profile=default-2")["stop"]
        wait_for(lambda: "default-2" not in rows(), "paused duplicate shutdown")
        assert rows()["default"]["alive"]
        assert api("stop")["stop"]
        wait_for(lambda: not rows()["default"]["alive"], "default shutdown")
        assert not (root / "MAXBOT_INT28_QUIT.txt").exists()
        print("PASS: independent launch, pause, resume, stop and heartbeat cleanup")

        assert api("profiles", {"name": "demo", "config": config})["success"]
        assert api("run?profile=demo")["run"]
        wait_for(lambda: rows()["demo"]["alive"], "profile startup")
        # Every HH:MM:SS matches a colon. Only the demo profile is scheduled.
        config["advanced"]["idle_keyword"] = ":"
        assert api("save?profile=demo", config)["ok"]
        wait_for(lambda: rows()["demo"]["paused"], "scheduled pause")
        assert not rows()["default"]["paused"]
        config["advanced"]["resume_keyword"] = ":"
        assert api("save?profile=demo", config)["ok"]
        wait_for(lambda: not rows()["demo"]["paused"], "scheduled resume")
        assert api("stop?profile=demo")["stop"]
        wait_for(lambda: not rows()["demo"]["alive"], "profile shutdown")
        assert (root / "profiles/demo.json").is_file()
        try:
            api("stop?profile=invalid%20id")
            raise AssertionError("invalid profile accepted")
        except HTTPError as exc:
            assert exc.code == 400
        print("PASS: named profile, independent schedule and invalid ID handling")
    finally:
        if proc.poll() is None:
            for row in rows().values():
                if row["alive"]:
                    api("stop?profile=" + row["id"])
            wait_for(lambda: not any(r["alive"] for r in rows().values()), "test cleanup")
            api("shutdown")
            proc.wait(timeout=5)
        page.shutdown()
        page.server_close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin-dir", type=Path, default=Path(__file__).resolve().parents[1] / "target/release")
    binary = "tickets-hunter-settings" + (".exe" if os.name == "nt" else "")
    with tempfile.TemporaryDirectory() as directory:
        check(parser.parse_args().bin_dir.resolve() / binary, Path(directory))
