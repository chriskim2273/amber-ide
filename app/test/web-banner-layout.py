"""Exercise the built /app and its real terminal against an isolated web transport."""
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from threading import Thread
import json
import os

from playwright.sync_api import expect, sync_playwright


class Assets(SimpleHTTPRequestHandler):
    def log_message(self, *_):
        pass


root = Path(__file__).resolve().parents[1] / "out" / "web"
session = {"name": "amber-1-1-0-banner", "cwd": "/tmp", "kind": "shell", "alive": True}
with ThreadingHTTPServer(("127.0.0.1", 0), partial(Assets, directory=root)) as server:
    Thread(target=server.serve_forever, daemon=True).start()
    with sync_playwright() as playwright:
        browser = playwright.chromium.launch(executable_path=os.environ.get("CHROME_BIN"))
        page = browser.new_page(viewport={"width": 1280, "height": 800})
        page.route("**/api/**", lambda route: route.fulfill(json={"home": "/home/dev"}))
        sockets = []

        def connect(socket):
            sockets.append(socket)
            socket.send(json.dumps({"t": "sessions", "sessions": [session]}))

        page.route_web_socket("**/ws", connect)
        page.goto(f"http://127.0.0.1:{server.server_port}/index.html")
        terminal = page.locator(".xterm")
        expect(terminal).to_be_visible()
        node = terminal.element_handle()
        bounds = terminal.bounding_box()

        def check_terminal():
            assert node.evaluate("element => element === document.querySelector('.xterm')")
            assert terminal.bounding_box() == bounds

        sockets[0].send(json.dumps({"t": "error", "msg": "regression probe"}))
        expect(page.get_by_text("daemon error: regression probe")).to_be_visible()
        check_terminal()
        page.get_by_role("button", name="dismiss error").click()
        expect(page.get_by_text("daemon error: regression probe")).to_have_count(0)
        check_terminal()
        sockets[0].close(code=1000, reason="test disconnect")
        banner = page.get_by_text("daemon disconnected — reconnecting…")
        expect(banner).to_be_visible()
        check_terminal()
        expect(banner).to_have_count(0)
        check_terminal()
        browser.close()
