"""Drive phone swipes through both Amber Web terminals and inspect PTY input."""
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from threading import Thread
import json
import os
import re

from playwright.sync_api import expect, sync_playwright


app = Path(__file__).resolve().parents[1]
legacy = app.parent / "crates" / "amber" / "assets"
session = {
    "name": "amber-1-1-0-scroll", "title": "Scroll fixture", "cwd": "/tmp",
    "kind": "claude", "run_state": "claude", "alive": True, "cols": 80, "rows": 24,
}


class Assets(SimpleHTTPRequestHandler):
    def translate_path(self, path):
        if path in {"/", "/app.js", "/style.css", "/xterm.js", "/xterm.css", "/xterm-unicode-graphemes.js"}:
            return str(legacy / (path[1:] or "index.html"))
        if path == "/app":
            path = "/index.html"
        return super().translate_path(path)

    def log_message(self, *_):
        pass


def swipe(cdp, bounds, dy, fingers=1):
    x = round(bounds["x"] + bounds["width"] / 2)
    y = round(bounds["y"] + bounds["height"] / 2)
    points = [{"x": x + 20 * n, "y": y, "id": n} for n in range(fingers)]
    cdp.send("Input.dispatchTouchEvent", {"type": "touchStart", "touchPoints": points})
    moved = [{**point, "y": y + dy} for point in points]
    cdp.send("Input.dispatchTouchEvent", {"type": "touchMove", "touchPoints": moved})
    cdp.send("Input.dispatchTouchEvent", {"type": "touchEnd", "touchPoints": []})


def check_pinch(page, cdp, bounds):
    x = round(bounds["x"] + bounds["width"] / 2)
    y = round(bounds["y"] + bounds["height"] / 2)
    scale = page.evaluate("visualViewport.scale")
    page.evaluate("""() => {
        window.pinchScales = [];
        visualViewport.addEventListener('resize', () => pinchScales.push(visualViewport.scale));
    }""")
    for offset in (20, 40, 70, 100):
        cdp.send("Input.dispatchTouchEvent", {
            "type": "touchStart" if offset == 20 else "touchMove",
            "touchPoints": [{"x": x - offset, "y": y, "id": 0}, {"x": x + offset, "y": y, "id": 1}],
        })
    cdp.send("Input.dispatchTouchEvent", {"type": "touchEnd", "touchPoints": []})
    scales = page.evaluate("[...pinchScales, visualViewport.scale]")
    assert all(value == scale for value in scales), f"{page.url}: pinch changed page scale to {scales}"


def check_chrome_zoom(browser, origin, path, actions=False):
    page = browser.new_page(viewport={"width": 390, "height": 844}, is_mobile=True, has_touch=True)
    rows = [{**session, "name": f"amber-1-1-{i}-pinch{i}", "slot": i + 1} for i in range(3)]
    page.route("**/api/**", lambda route: route.fulfill(json={"home": "/home/dev", "sessions": rows}))
    sent = []

    def connect(socket):
        socket.send(json.dumps({"t": "sessions", "sessions": rows}))
        socket.on_message(lambda message: sent.append(message))

    page.route_web_socket("**/ws", connect)
    page.goto(origin + path)
    target = page.locator(".row" if path == "/" else ".pocket-session-open").first
    if actions:
        page.locator(".pocket-session-actions").first.tap()
        target = page.locator(".pocket-sheet")
    expect(target).to_be_visible()
    assert "user-scalable=no" not in page.locator('meta[name="viewport"]').get_attribute("content")
    assert target.evaluate("""el => el.dispatchEvent(new WheelEvent('wheel', {
        bubbles: true, cancelable: true, ctrlKey: true, deltaY: 100
    }))""")
    for event in ("gesturestart", "gesturechange"):
        assert target.evaluate(
            "(el, type) => el.dispatchEvent(new Event(type, { bubbles: true, cancelable: true }))", event
        )
    bounds = target.bounding_box()
    x = round(bounds["x"] + bounds["width"] / 2)
    y = round(bounds["y"] + bounds["height"] / 2)
    cdp = page.context.new_cdp_session(page)
    for offset in (20, 40, 60, 80, 100):
        cdp.send("Input.dispatchTouchEvent", {
            "type": "touchStart" if offset == 20 else "touchMove",
            "touchPoints": [{"x": x - offset, "y": y, "id": 0}, {"x": x + offset, "y": y, "id": 1}],
        })
    cdp.send("Input.dispatchTouchEvent", {"type": "touchEnd", "touchPoints": []})
    page.wait_for_function("visualViewport.scale > 1.1", timeout=3000)
    assert all(isinstance(e, str) and json.loads(e)["t"] != "resize" for e in sent), sent
    page.close()


def check_long_press(browser, origin, tablet):
    viewport = {"width": 1180, "height": 820} if tablet else {"width": 390, "height": 844}
    page = browser.new_page(viewport=viewport, is_mobile=True, has_touch=True)
    rows = [session]
    if tablet:
        rows.append({**session, "name": "amber-1-1-1-other", "kind": "shell", "run_state": None})
    page.route("**/api/**", lambda route: route.fulfill(json={"home": "/home/dev", "sessions": rows}))
    inputs = []

    def connect(socket):
        socket.send(json.dumps({"t": "sessions", "sessions": rows}))
        target = None

        def receive(message):
            nonlocal target
            if isinstance(message, bytes):
                inputs.append((target, message))
            elif json.loads(message)["t"] == "open":
                target = json.loads(message)["name"]
                socket.send(json.dumps({"t": "backlog", "name": target}))
                socket.send(b"\x1b[?2004h\x1b[?1000h\x1b[?1006hReady")

        socket.on_message(receive)

    page.route_web_socket("**/ws", connect)
    page.goto(origin + "/app")
    if not tablet:
        page.get_by_role("button", name="Open Scroll fixture").tap()
    screens = page.locator(".xterm-screen:visible")
    expect(screens).to_have_count(len(rows))
    screen = screens.last
    expect(screen.get_by_text("Ready", exact=False)).to_be_visible()
    page.evaluate("""() => {
        window.reads = 0;
        Object.defineProperty(navigator, 'clipboard', {
            value: {readText: async () => { window.reads++; return 'mobile paste'; }}
        });
    }""")
    bounds = screen.bounding_box()
    x = round(bounds["x"] + bounds["width"] - 12)
    y = round(bounds["y"] + bounds["height"] / 2)
    cdp = page.context.new_cdp_session(page)
    paste = page.get_by_role("button", name="Paste", exact=True)

    def hold(fingers=1, move=0, cancel=False):
        points = [{"x": x - n * 30, "y": y, "id": n} for n in range(fingers)]
        cdp.send("Input.dispatchTouchEvent", {"type": "touchStart", "touchPoints": points})
        if move:
            cdp.send("Input.dispatchTouchEvent", {"type": "touchMove", "touchPoints": [{"x": x - move, "y": y, "id": 0}]})
        if cancel:
            cdp.send("Input.dispatchTouchEvent", {"type": "touchCancel", "touchPoints": []})
        page.wait_for_timeout(650)
        if not cancel:
            cdp.send("Input.dispatchTouchEvent", {"type": "touchEnd", "touchPoints": []})

    field = page.locator(".xterm-helper-textarea:visible").last
    field.evaluate("el => el.blur()")
    hold(move=40)
    expect(field).not_to_be_focused()
    expect(paste).to_be_hidden()
    hold(fingers=2)
    expect(field).not_to_be_focused()
    expect(paste).to_be_hidden()
    hold(cancel=True)
    expect(field).not_to_be_focused()
    expect(paste).to_be_hidden()
    inputs.clear()
    hold()
    expect(paste).to_be_visible(timeout=1200)
    expect(field).not_to_be_focused()
    assert page.evaluate("reads") == 0 and not inputs, inputs
    page.keyboard.press("Escape")
    expect(paste).to_be_hidden()
    if tablet:
        screens.first.tap()
        page.wait_for_timeout(600)
        expect(paste).to_be_hidden()
    inputs.clear()
    hold()
    paste.tap(timeout=1500)
    expect(paste).to_be_hidden()
    for _ in range(20):
        if inputs:
            break
        page.wait_for_timeout(25)
    assert page.evaluate("reads") == 1
    assert inputs == [(rows[-1]["name"], b"\x1b[200~mobile paste\x1b[201~")], inputs
    page.close()


def check_scroll(browser, origin, path, kind):
    active_session = {**session, "kind": kind}
    page = browser.new_page(viewport={"width": 390, "height": 844}, is_mobile=True, has_touch=True)
    page.route("**/api/**", lambda route: route.fulfill(json={"home": "/home/dev", "sessions": [active_session]}))
    inputs = []
    terminals = []

    def connect(socket):
        socket.send(json.dumps({"t": "sessions", "sessions": [active_session]}))

        def on_message(message):
            if isinstance(message, bytes):
                inputs.append(message)
            elif json.loads(message).get("t") == "open":
                terminals.append(socket)
                if path != "/":
                    socket.send(json.dumps({"t": "backlog", "name": session["name"]}))
                socket.send(b"\x1b[?1049h\x1b[?1000h\x1b[?1006hFullscreen ready")

        socket.on_message(on_message)

    page.route_web_socket("**/ws", connect)
    page.goto(origin + path)
    page.get_by_role("button", name="Scroll fixture" if path == "/" else "Open Scroll fixture").tap()
    screen = page.locator(".xterm-screen:visible")
    expect(screen.get_by_text("Fullscreen ready", exact=False)).to_be_visible()
    bounds = screen.bounding_box()
    cdp = page.context.new_cdp_session(page)

    inputs.clear()
    check_pinch(page, cdp, bounds)
    assert screen.evaluate("""(el) => !el.dispatchEvent(new WheelEvent('wheel', {
        bubbles: true, cancelable: true, ctrlKey: true, deltaY: 100
    }))"""), f"{path}: Ctrl+wheel zoom was not canceled"
    for event in ("gesturestart", "gesturechange"):
        assert screen.evaluate(
            "(el, type) => !el.dispatchEvent(new Event(type, { bubbles: true, cancelable: true }))", event
        ), f"{path}: {event} zoom was not canceled"
    assert inputs == [], (path, inputs)

    for fingers in ((1, 2) if kind == "claude" else (2,)):
        for dy, button in [(100, 64), (-100, 65)]:
            inputs.clear()
            swipe(cdp, bounds, dy, fingers=fingers)
            assert inputs, f"{path}: {fingers}-finger swipe did not reach the {kind} PTY"
            expected = rb"\x1b\[<%d;[1-9]\d*;[1-9]\d*M" % button
            assert all(re.fullmatch(expected, data) for data in inputs), (path, kind, inputs)

    if kind != "claude":
        page.close()
        return

    inputs.clear()
    terminals[-1].send(b"\x1b[?1000l\x1b[?1006l\r\nMouse disabled")
    expect(screen.get_by_text("Mouse disabled", exact=False)).to_be_visible()
    swipe(cdp, bounds, 100)
    # Quiet interval after touchend: late inertia must not add bytes either.
    # A mouse-disabled alternate-screen swipe contributes zero bytes.
    page.wait_for_timeout(600)
    assert inputs == [], (path, inputs)
    textarea = page.locator(".xterm-helper-textarea:visible")
    textarea.evaluate("(el) => el.blur()")
    page.get_by_role("button", name="Page Up").tap()
    expect(textarea).not_to_be_focused()
    page.get_by_role("button", name="Page Down").tap()
    expect(textarea).not_to_be_focused()
    textarea.focus()
    page.get_by_role("button", name="Page Up").tap()
    expect(textarea).to_be_focused()
    # The websocket route callback runs asynchronously after each tap.
    for _ in range(20):
        if len(inputs) >= 3:
            break
        page.wait_for_timeout(25)
    page.wait_for_timeout(600)
    assert inputs == [b"\x1b[5~", b"\x1b[6~", b"\x1b[5~"], (path, inputs)

    # Mouse reporting toggled off mid-swipe: the gesture stays with its
    # owner, so neither the move nor its inertia may add bytes.
    inputs.clear()
    terminals[-1].send(b"\x1b[?1000h\x1b[?1006hMouse back on")
    expect(screen.get_by_text("Mouse back on", exact=False)).to_be_visible()
    cx = round(bounds["x"] + bounds["width"] / 2)
    cy = round(bounds["y"] + bounds["height"] / 2)
    cdp.send("Input.dispatchTouchEvent", {"type": "touchStart", "touchPoints": [{"x": cx, "y": cy, "id": 0}]})
    terminals[-1].send(b"\x1b[?1000l\x1b[?1006lMouse off again")
    expect(screen.get_by_text("Mouse off again", exact=False)).to_be_visible()
    cdp.send("Input.dispatchTouchEvent", {"type": "touchMove", "touchPoints": [{"x": cx, "y": cy + 100, "id": 0}]})
    cdp.send("Input.dispatchTouchEvent", {"type": "touchEnd", "touchPoints": []})
    page.wait_for_timeout(600)
    assert inputs == [], (path, inputs)

    inputs.clear()
    terminals[-1].send(b"\x1b[?1049l" + b"Output line\r\n" * 70 + b"Latest line")
    latest = screen.get_by_text("Latest line", exact=False)
    expect(latest).to_be_visible()
    swipe(cdp, bounds, 100, fingers=2)
    expect(latest).to_have_count(0)
    assert inputs == [], (path, inputs)
    page.close()


def check_legacy_freshness(browser, origin):
    page = browser.new_page(viewport={"width": 390, "height": 844}, is_mobile=True, has_touch=True)
    page.route("**/api/**", lambda route: route.fulfill(json={"sessions": [session], "upstreamFresh": False}))
    links, sent = [], []

    def send_list(fresh):
        links[0].send(json.dumps({"t": "sessions", "sessions": [session], "upstreamFresh": fresh}))

    def connect(socket):
        links.append(socket)
        socket.on_message(lambda message: sent.append(message))
        send_list(False)

    page.route_web_socket("**/ws", connect)
    page.goto(origin + "/")
    row = page.get_by_role("button", name="Scroll fixture")
    expect(page.get_by_text("Session service unavailable", exact=False)).to_be_visible()
    row.tap()
    expect(page.get_by_text("Reconnect to open", exact=False)).to_be_visible()
    assert not sent
    send_list(True)
    expect(page.get_by_text("Reconnect to open", exact=False)).to_be_hidden()
    row.tap()
    key = page.locator('#keybar [data-key="enter"]')
    expect(key).to_be_enabled()
    links[0].send(json.dumps({"t": "upstream", "fresh": False}))
    expect(key).to_be_disabled()
    page.keyboard.type("x")
    send_list(True)
    expect(key).to_be_enabled()
    assert [json.loads(m) for m in sent] == [
        {"t": "focus", "name": session["name"]}, {"t": "open", "name": session["name"]},
    ], sent
    page.close()


def check_fixed_grid(browser, origin):
    page = browser.new_page(viewport={"width": 320, "height": 568}, is_mobile=True, has_touch=True)
    rows = [{**session, "branch": "fix/after-refunds", "slot": 2},
            {**session, "name": "amber-1-1-1-other", "branch": "fix/after-tax", "slot": 20}]
    links, events = [], []
    page.route("**/api/**", lambda route: route.fulfill(json={"sessions": rows}))

    def connect(socket):
        links.append(socket)
        socket.send(json.dumps({"t": "sessions", "sessions": rows}))
        socket.on_message(lambda message: events.append(message))

    page.route_web_socket("**/ws", connect)
    page.goto(origin + "/")
    search = page.get_by_role("searchbox")
    search.fill("refunds")
    expect(page.locator(".row")).to_have_count(1)
    search.fill("#2")
    expect(page.locator(".row")).to_have_count(1)
    page.locator(".row").tap()
    page.evaluate("""() => Object.defineProperty(navigator, 'clipboard', {
        value: {readText: () => new Promise(resolve => window.finishPaste = resolve)}
    })""")
    page.get_by_role("button", name="Paste").tap()
    page.get_by_role("button", name="Back to session list").tap()
    search.fill("#20")
    page.locator(".row").tap()
    page.evaluate("finishPaste('stale')")
    links[0].send(json.dumps({"t": "error", "msg": "daemon unreachable"}))
    expect(page.get_by_role("button", name="Page Up")).to_be_disabled()
    links[0].send(json.dumps({"t": "sessions", "sessions": rows}))
    expect(page.get_by_role("button", name="Page Up")).to_be_enabled()
    page.get_by_role("button", name="Zoom in").tap()
    page.go_back()
    expect(search).to_have_value("#20")
    assert all(isinstance(e, str) and json.loads(e)["t"] != "resize" for e in events), events
    page.close()


with ThreadingHTTPServer(("127.0.0.1", 0), partial(Assets, directory=app / "out" / "web")) as server:
    Thread(target=server.serve_forever, daemon=True).start()
    with sync_playwright() as playwright:
        browser = playwright.chromium.launch(executable_path=os.environ.get("CHROME_BIN"), args=["--disable-webgl"])
        origin = f"http://127.0.0.1:{server.server_port}"
        for tablet in (False, True):
            check_long_press(browser, origin, tablet)
        for path in ("/app", "/"):
            check_chrome_zoom(browser, origin, path)
            for kind in ("claude", "codex"):
                check_scroll(browser, origin, path, kind)
        check_chrome_zoom(browser, origin, "/app", actions=True)
        check_fixed_grid(browser, origin)
        check_legacy_freshness(browser, origin)
        browser.close()
