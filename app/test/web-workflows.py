"""Regression scenarios for the built Amber web UI. Only synthetic terminals."""
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
import json
import os
import re
from pathlib import Path
from threading import Thread
import unittest

from playwright.sync_api import expect, sync_playwright


class Assets(SimpleHTTPRequestHandler):
    def log_message(self, *_):
        pass


def session(slot):
    group, index = divmod(slot - 1, 8)
    return dict(name=f"amber-{group+1}-{index//3+1}-{index%3}-fixture{slot}",
                slot=slot, cwd="/home/dev/storefront", alive=True, kind="codex",
                title="Verify checkout totals" if slot <= 2 else f"Review {slot}",
                branch="fix/rounding-in-checkout-total-after-" + ("refunds" if slot == 2 else "discounts"),
                run_state={6: "memory-suspended", 7: "shell-fallback", 10: "claude-retrying"}.get(slot, "claude"))


class WebWorkflows(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        root = Path(__file__).resolve().parents[1] / "out" / "web"
        cls.server = ThreadingHTTPServer(("127.0.0.1", 0), partial(Assets, directory=root))
        Thread(target=cls.server.serve_forever, daemon=True).start()
        cls.pw = sync_playwright().start()
        cls.browser = cls.pw.chromium.launch(executable_path=os.environ.get("CHROME_BIN"))

    @classmethod
    def tearDownClass(cls):
        cls.browser.close()
        cls.pw.stop()
        cls.server.shutdown()
        cls.server.server_close()

    def setUp(self):
        self.rows = [session(i) for i in range(1, 41)]
        self.sockets, self.panes, self.inputs, self.sent, self.errors = [], {}, [], [], []
        self.input_targets = []
        self.fresh = None
        self.layout_reads = 0

    def connect(self, sock):
        self.sockets.append(sock)
        self.send_list(sock)

        def receive(raw):
            if isinstance(raw, bytes):
                self.inputs.append(raw)
                self.input_targets.append(next((name for name, link in self.panes.items() if link is sock), None))
                return
            message = json.loads(raw)
            self.sent.append(message)
            if message["t"] == "open":
                self.panes[message["name"]] = sock
                sock.send(json.dumps(dict(t="backlog", name=message["name"])))
                sock.send(b"Ready")

        sock.on_message(receive)

    def set_offline(self, offline):
        # The page refuses its own connections. Closing them in connect() waits for
        # an answer inside a callback, and Playwright can hang there for good.
        self.p.evaluate("""offline => {
            const Online = window.OnlineWebSocket ??= window.WebSocket
            window.WebSocket = !offline ? Online
                : class extends Online { constructor() { super(`ws://${location.host}/refused`) } }
        }""", offline)

    def send_list(self, sock=None):
        message = dict(t="sessions", sessions=self.rows)
        if self.fresh is not None:
            message["upstreamFresh"] = self.fresh
        (sock or self.sockets[0]).send(json.dumps(message))

    def launch(self, width=390, height=844, touch=True, status=200):
        p = self.p = self.browser.new_page(viewport=dict(width=width, height=height),
                                          is_mobile=touch, has_touch=touch, reduced_motion="reduce")
        self.addCleanup(p.close)
        p.on("pageerror", lambda e: self.errors.append(str(e)))
        p.set_default_timeout(3500)
        def api(request):
            if request.request.url.endswith("/api/layout") and request.request.method == "GET":
                self.layout_reads += 1
            layout = {"version": 1, "workspaces": {str(i): {"label": f"Long workspace name {i}", "tabs": {}}
                                                   for i in range(1, 6)}}
            request.fulfill(status=status, json={"home": "/home/dev", "text": json.dumps(layout), "version": None})
        p.route("**/api/**", api)
        p.route_web_socket("**/ws", self.connect)
        p.goto(f"http://127.0.0.1:{self.server.server_port}/index.html")
        if status == 200 and self.rows:
            expect(p.locator(".pocket-session-open" if touch else ".xterm").first).to_be_visible()
        return p

    def tearDown(self):
        self.assertEqual(self.errors, [])

    def test_capabilities(self):
        p = self.launch(1024, 768, False)
        p.locator('[aria-label="workspace tools"]').click()
        expect(p.locator(".tools-popover")).to_be_visible()
        for text in ("View and set", "Save workspace", "Load workspace"):
            expect(p.locator(".tools-popover").get_by_text(text, exact=False)).to_have_count(0)
        expect(p.locator(".tools-popover").get_by_text("Task manager", exact=True)).to_be_visible()
        p.keyboard.press("Escape")
        p.locator(".pane-create").click()
        expect(p.get_by_role("menuitem").filter(has_text="Editor")).to_have_count(0)
        self.assertLessEqual(p.locator(".toolbar").evaluate("e=>e.scrollWidth-e.clientWidth"), 1)

    def test_first_layout_is_consumed_once(self):
        p = self.launch()
        self.assertEqual(self.layout_reads, 1)
        expect(p.get_by_role("button", name="Long workspace name 2", exact=True)).to_be_visible()
        # A later explicit reload must read current host state, never the prefetch.
        p.evaluate("() => window.amber.loadLayout()")
        self.assertEqual(self.layout_reads, 2)

    def test_cached_list_and_upstream_loss(self):
        self.fresh = False
        p = self.launch()
        expect(p.locator(".pocket-machine")).to_contain_text("last known")
        expect(p.locator(".pocket-nav button").last).to_be_disabled()
        p.evaluate("name=>amber.killSession(name)", self.rows[0]["name"])
        self.fresh = True
        self.send_list()
        expect(p.locator(".pocket-machine")).to_contain_text("Connected")
        self.assertFalse(any(m["t"] == "kill" for m in self.sent))
        p.locator(".pocket-session-open").first.tap()
        screen = p.locator(".xterm-screen:visible").first
        expect(screen).to_contain_text("Ready")
        node = screen.element_handle()
        self.sockets[0].send(json.dumps(dict(t="upstream", fresh=False)))
        expect(p.locator('[data-key="enter"]')).to_be_disabled()
        self.sockets[0].send(json.dumps(dict(t="sessions", sessions=[], upstreamFresh=False)))
        p.locator(".xterm textarea:visible").first.focus()
        p.keyboard.type("x")
        self.send_list()
        expect(p.locator('[data-key="enter"]')).to_be_enabled()
        self.assertTrue(node.evaluate("el=>el.isConnected"))
        self.assertEqual(self.inputs, [])
        p.locator('[data-key="enter"]').tap()
        for _ in range(20):
            if self.inputs:
                break
            p.wait_for_timeout(25)
        self.assertEqual(self.inputs, [b"\r"])

    def test_offline_writes(self):
        p = self.launch()
        self.set_offline(True)
        self.sockets[0].close(code=1000, reason="lost control")
        expect(p.locator(".pocket-machine")).to_contain_text("Reconnecting")
        p.evaluate("""name=>{amber.killSession(name);amber.createSession('amber-1-1-3-test','/home/dev','shell')}""",
                   self.rows[0]["name"])
        self.set_offline(False)
        expect(p.locator(".pocket-machine")).to_contain_text("Connected")
        self.assertFalse(any(m["t"] in ("kill", "create") for m in self.sent))

    def test_sheet_isolation(self):
        p = self.launch()
        p.locator(".pocket-session-open").first.tap()
        p.locator(".pocket-focus-actions").tap()
        for key in ["Tab", "Shift+Tab", "Shift+Tab", "Tab"]:
            p.keyboard.press(key)
            self.assertTrue(p.evaluate("!!document.activeElement.closest('[role=dialog]')"))
        p.keyboard.press("Escape")
        expect(p.locator(".pocket-sheet")).to_have_count(0)
        self.assertEqual(self.inputs, [])

    def test_stale_target(self):
        p = self.launch()
        p.locator(".pocket-session-actions").first.tap()
        self.rows[0].update(title="Renamed elsewhere", run_state="memory-suspended")
        self.send_list()
        expect(p.locator(".pocket-sheet")).to_contain_text("Renamed elsewhere")
        p.locator(".pocket-sheet-actions .danger").tap()
        expect(p.get_by_role("button", name="Cancel", exact=True)).to_be_focused()
        self.rows.pop(0)
        self.send_list()
        expect(p.get_by_role("button", name="Kill", exact=True).and_(p.locator(":enabled"))).to_have_count(0)
        self.assertFalse(any(m["t"] == "kill" for m in self.sent))

    def test_independent_connections(self):
        p = self.launch()
        p.locator(".pocket-session-open").first.tap()
        expect(p.locator(".xterm-screen:visible").first).to_contain_text("Ready")
        node = p.locator(".xterm:visible").first.element_handle()
        self.panes[self.rows[0]["name"]].close(code=1000, reason="pane dropped")
        expect(p.locator(".pocket-focus-head")).to_contain_text("Input paused")
        expect(p.locator('[data-key="enter"]')).to_be_disabled()
        expect(p.locator(".pocket-focus-head")).not_to_contain_text("Input paused")
        self.assertTrue(node.evaluate("e=>e.isConnected"))
        self.set_offline(True)
        self.sockets[0].close(code=1000, reason="control dropped")
        expect(p.locator(".pocket-focus-head")).to_contain_text("Reconnecting")
        p.locator(".pocket-focus-back").tap()
        expect(p.locator(".pocket-command")).to_be_visible()

    def test_landscape_swipes(self):
        p = self.launch(740, 360)
        cdp = p.context.new_cdp_session(p)
        for width, height in [(740, 360), (820, 520), (568, 320)]:
            p.set_viewport_size(dict(width=width, height=height))
            box = p.locator(".pocket-command-scroll")
            box.evaluate("e=>e.scrollTop=0")
            last = p.locator(".pocket-session-open").last
            for _ in range(64):
                bounds = box.bounding_box()
                if last.bounding_box()["y"] + last.bounding_box()["height"] <= bounds["y"] + bounds["height"] + 1:
                    break
                for i in range(6):
                    cdp.send("Input.dispatchTouchEvent", {
                        "type": "touchStart" if i == 0 else "touchMove",
                        "touchPoints": [{"x": width//2, "y": bounds["y"] + bounds["height"]*(.94-.18*i)}]})
                cdp.send("Input.dispatchTouchEvent", {"type": "touchEnd", "touchPoints": []})
                p.wait_for_timeout(35)
                self.assertGreater(box.evaluate("e=>e.scrollTop"), 0, width)
            expect(last).to_be_in_viewport(ratio=0.9)
            self.assertLessEqual(box.evaluate("e=>e.scrollWidth-e.clientWidth"), 1)
            last.tap()
            expect(p.locator(".pocket-focus-head")).to_contain_text("#40")
            p.locator(".pocket-focus-back").tap()
            expect(box).to_be_visible()

    def test_find_and_return(self):
        p = self.launch()
        target = p.locator(".pocket-session-open").nth(31)
        target.scroll_into_view_if_needed()
        box = p.locator(".pocket-command-scroll")
        start = box.evaluate("e=>e.scrollTop")
        target.tap()
        p.locator(".pocket-focus-back").tap()
        expect(box).to_be_visible()
        self.assertLess(abs(box.evaluate("e=>e.scrollTop")-start), 90)
        p.get_by_role("searchbox").fill("after-refunds")
        expect(p.locator(".pocket-session-open")).to_have_count(1)
        p.locator(".pocket-session-open").tap()
        expect(p.locator(".pocket-focus-head")).to_contain_text("#2")
        p.set_viewport_size(dict(width=844, height=390))
        expect(p.locator(".pocket-focus-head")).to_be_visible()
        p.locator(".pocket-focus-back").tap()
        expect(p.get_by_role("searchbox")).to_have_value("after-refunds")

    def test_attention_and_search(self):
        p = self.launch(320, 568)
        urgent = p.locator(".pocket-urgent")
        urgent.tap()
        expect(p.locator(".pocket-session-open")).to_have_count(2)
        expect(p.locator(".pocket-session-list")).to_contain_text("Review 10")
        urgent.tap()
        p.get_by_role("searchbox").fill("#3")
        expect(p.locator(".pocket-session-open")).to_have_count(1)
        p.get_by_role("searchbox").fill("storefront refunds")
        expect(p.locator(".pocket-session-open")).to_have_count(1)
        expect(p.locator(".pocket-session-open")).to_contain_text("after-refunds")
        p.get_by_role("searchbox").fill("unmatched")
        expect(p.get_by_text("No matching sessions")).to_be_visible()
        p.get_by_role("button", name="Clear filters").tap()
        expect(p.locator(".pocket-session-open")).to_have_count(40)

    def test_verified_create(self):
        p = self.launch()
        p.locator(".pocket-nav").get_by_text("New").tap()
        folder = p.locator(".pocket-sheet input[list]")
        folder.fill("relative")
        expect(p.locator(".pocket-create")).to_be_disabled()
        folder.fill("/home/dev/api")
        p.get_by_label("Destination tab").select_option("2:2")
        p.locator(".pocket-create").tap()
        expect(p.locator(".pocket-sheet")).to_contain_text("Waiting for confirmation")
        expect(p.locator(".pocket-create")).to_be_disabled()
        requests = [m for m in self.sent if m["t"] == "create"]
        self.assertEqual(len(requests), 1)
        request = requests[0]
        self.assertTrue(request["name"].startswith("amber-2-2-"))
        self.assertEqual(request["cwd"], "/home/dev/api")
        self.assertEqual(len(self.rows), 40)
        self.rows.append({**session(41), "name": request["name"], "cwd": request["cwd"], "kind": "shell"})
        self.send_list()
        expect(p.locator(".pocket-sheet")).to_have_count(0)
        expect(p.locator(".pocket-command")).to_contain_text("Created")
        expect(p.locator(".pocket-session-open")).to_have_count(41)

    def test_focus_tools(self):
        self.rows[0].update(kind="pi")
        p = self.launch()
        p.locator(".pocket-session-chat").first.tap()
        p.locator(".pocket-focus-actions").tap()
        p.get_by_text("Open terminal", exact=True).tap()
        expect(p.locator(".pocket-focus-head").get_by_text("Terminal", exact=True)).to_have_attribute("aria-pressed", "true")
        p.locator(".pocket-focus-actions").tap()
        actions = p.locator(".pocket-sheet")
        for label in ["Paste", "Edit title", "Protect", "Find in terminal", "Text size"]:
            expect(actions.get_by_text(label, exact=True)).to_be_visible()
        actions.get_by_text("Find in terminal", exact=True).tap()
        expect(p.get_by_label("find in pane")).to_be_visible()

    def test_ctrl_character(self):
        p = self.launch()
        p.locator(".pocket-session-open").first.tap()
        p.locator('[data-key="ctrl"]').tap()
        p.keyboard.type("d")
        expect(p.locator('[data-key="ctrl"]')).to_have_attribute("aria-pressed", "false")
        p.locator('[data-key="enter"]').tap()
        expect(p.locator(".xterm textarea:visible").first).to_be_focused()
        for _ in range(20):
            if len(self.inputs) >= 2:
                break
            p.wait_for_timeout(25)
        self.assertEqual(self.inputs, [b"\x04", b"\r"])
        p.locator('[data-key="ctrl"]').tap()
        p.locator(".pocket-focus-actions").tap()
        p.keyboard.press("Escape")
        expect(p.locator('[data-key="ctrl"]')).to_have_attribute("aria-pressed", "false")
        expect(p.get_by_role("button", name="Show arrows and paging")).to_be_visible()

    def test_keyboard_tabs(self):
        p = self.launch(1100, 692, False)
        tabs = p.locator('.tabbar [role="tab"]')
        expect(tabs).to_have_count(3)
        expect(tabs.locator('button')).to_have_count(0)
        tabs.first.focus()
        p.keyboard.press("End")
        expect(tabs.last).to_be_focused()
        expect(tabs.first).to_have_attribute("aria-selected", "true")
        p.keyboard.press("Enter")
        expect(tabs.last).to_have_attribute("aria-selected", "true")
        expect(p.locator('.tabbar [role="tab"][tabindex="0"]')).to_have_count(1)
        handle = p.get_by_role("separator", name="Resize panes").first
        handle.focus()
        p.keyboard.press("Enter")
        expect(handle).to_have_attribute("aria-valuenow", "50")

    def test_access_required(self):
        p = self.launch(status=401)
        expect(p.get_by_text("Remote access", exact=False)).to_be_visible()
        self.assertFalse(self.sockets)
        self.assertEqual(self.layout_reads, 0)

    def test_access_retry(self):
        p = self.launch(status=429)
        expect(p.get_by_text("Too many attempts", exact=False)).to_be_visible()
        self.assertFalse(self.sockets)
        p.route("**/api/**", lambda route: route.fulfill(json={"home": "/home/dev", "text": "{}"}))
        p.get_by_role("button", name="Retry").click()
        expect(p.locator(".pocket-session-open")).to_have_count(40)

    def test_armed_ctrl_with_external_keyboard(self):
        p = self.launch()
        p.locator(".pocket-session-open").first.tap()
        ctrl = p.locator('[data-key="ctrl"]')
        for key in ("Enter", "ArrowUp", "Control+x", "Space", "Escape"):
            ctrl.tap()
            p.keyboard.press(key)
            expect(ctrl).to_have_attribute("aria-pressed", "false")
        p.keyboard.type("a")
        for _ in range(20):
            if len(self.inputs) >= 6:
                break
            p.wait_for_timeout(25)
        self.assertEqual(self.inputs, [b"\r", b"\x1b[1;5A", b"\x18", b"\x00", b"\x1b", b"a"])

    def test_tap_reopens_terminal_input(self):
        self.rows = [session(1)]
        p = self.launch()
        p.locator(".pocket-session-open").first.tap()
        screen = p.locator(".xterm-screen:visible")
        field = p.locator(".xterm textarea:visible")
        expect(screen.get_by_text("Ready", exact=False)).to_be_visible()
        # Model a browser that omits compatibility mouse events after a tap.
        field.evaluate("""field => {
            field.blur()
            window.focusEvents = []
            field.addEventListener('focus', () => focusEvents.push('focus'))
            field.addEventListener('blur', () => focusEvents.push('blur'))
            window.addEventListener('touchend', e => e.preventDefault(), {passive: false})
        }""")
        screen.tap()
        expect(field).to_be_focused(timeout=1000)
        self.assertEqual(p.evaluate("focusEvents"), ["focus"])

        # Dismissing the keyboard can leave the same textarea focused. A second
        # tap needs a new focus event even if the terminal tracks focus changes.
        self.panes[self.rows[0]["name"]].send(b"\x1b[?1004h Tracking")
        expect(screen.get_by_text("Tracking", exact=False)).to_be_visible()
        self.inputs.clear()
        screen.tap()
        self.assertEqual(p.evaluate("focusEvents"), ["focus", "blur", "focus"])
        p.keyboard.insert_text("k")
        for _ in range(20):
            if self.inputs:
                break
            p.wait_for_timeout(25)
        self.assertEqual(self.inputs, [b"k"])

        # Never interrupt a live IME or bounce focus while typing.
        field.dispatch_event("compositionstart")
        screen.tap()
        field.dispatch_event("compositionend")
        p.evaluate("Object.defineProperty(visualViewport, 'height', {value: innerHeight - 300})")
        screen.tap()
        self.assertEqual(p.evaluate("focusEvents"), ["focus", "blur", "focus"])

    def test_software_input_and_composition(self):
        p = self.launch()
        p.locator(".pocket-session-open").first.tap()
        ctrl = p.locator('[data-key="ctrl"]')
        ctrl.tap()
        p.keyboard.insert_text("d")
        expect(ctrl).to_have_attribute("aria-pressed", "false")
        ctrl.tap()
        field = p.locator(".xterm textarea:visible").first
        field.dispatch_event("compositionstart")
        expect(ctrl).to_have_attribute("aria-pressed", "false")
        field.dispatch_event("compositionend")
        # xterm reads the composed text in a timer; typing before that is sent twice.
        field.evaluate("() => new Promise(done => setTimeout(done))")
        p.keyboard.insert_text("x")
        for _ in range(20):
            if len(self.inputs) >= 2:
                break
            p.wait_for_timeout(25)
        self.assertEqual(self.inputs, [b"\x04", b"x"])

    def test_mosaic_grid_and_actions(self):
        self.rows = [{**row, "cols": 100, "rows": 32} for row in self.rows[:3]]
        p = self.launch()
        p.get_by_role("button", name="Mosaic", exact=True).tap()
        screens = p.locator(".xterm-screen:visible")
        expect(screens).to_have_count(3)
        # The local renderer must retain the host columns even in a tiny tile.
        for screen in screens.all():
            self.assertGreater(screen.evaluate("e=>e.offsetWidth"), 700)
        self.assertFalse(any(m["t"] == "resize" for m in self.sent))
        p.get_by_role("button", name="pane actions").first.tap()
        p.get_by_role("menuitem", name="Move to…").tap()
        expect(p.get_by_role("menuitem", name="New tab")).to_be_visible()
        p.keyboard.press("Escape")
        p.locator(".mobile-bar button").last.tap()
        p.get_by_role("button", name="New tab").tap()
        expect(p.get_by_label("Destination tab")).to_have_value("1:2")
        self.assertFalse(any(m["t"] in ("move", "create", "resize") for m in self.sent))

    def test_chrome_focus_and_reader(self):
        p = self.launch(1280, 800, False)
        term = p.locator(".pane.focused .xterm textarea:visible").first
        term.focus()
        p.keyboard.press("Control+Shift+F6")
        expect(p.locator(".pane-picker-open")).to_be_focused()
        p.keyboard.press("Control+Shift+F6")
        expect(term).to_be_focused()
        self.assertFalse(self.inputs)
        p.get_by_role("button", name="keyboard shortcuts").click()
        p.get_by_role("checkbox", name="Screen reader mode", exact=False).check()
        p.keyboard.press("Escape")
        expect(p.locator(".xterm-accessibility")).to_have_count(1)

    def test_same_name_replacement(self):
        p = self.launch()
        p.locator(".pocket-session-actions").first.tap()
        p.locator(".pocket-sheet-actions .danger").tap()
        expect(p.get_by_role("button", name="Cancel", exact=True)).to_be_focused()
        self.rows[0].update(slot=101)
        self.send_list()
        expect(p.get_by_role("dialog", name="Kill session")).to_have_count(0)
        self.assertFalse(any(m["t"] == "kill" for m in self.sent))

    def test_freeze_tab_confirmation(self):
        p = self.launch(1280, 800, False)
        dialog = p.get_by_role("dialog", name="Freeze tab")
        tab2 = [r["name"] for r in self.rows if r["name"].startswith("amber-1-2-")]
        tab3 = [r["name"] for r in self.rows if r["name"].startswith("amber-1-3-")]

        def sent(kind):
            return [m["name"] for m in self.sent if m["t"] == kind]

        def assert_sent(kind, expected, start=0):
            for _ in range(80):
                if len(sent(kind)[start:]) >= len(expected):
                    break
                p.wait_for_timeout(25)
            self.assertCountEqual(sent(kind)[start:], expected)

        def open_modal(button, label):
            p.get_by_role("button", name=button, exact=True).click()
            expect(dialog).to_be_visible()
            expect(dialog).to_contain_text(label)
            expect(dialog).to_contain_text(f"{len(tab2) if label == 'tab 2' else len(tab3)} panes")
            expect(dialog.get_by_role("button", name="Cancel", exact=True)).to_be_focused()
            expect(dialog.get_by_role("button", name="Freeze tab", exact=True)).to_be_visible()

        def confirm_modal():
            dialog.get_by_role("button", name="Freeze tab", exact=True).click()
            expect(dialog).to_have_count(0)

        # Cancel and Escape dismiss without suspending.
        open_modal("Freeze tab 2", "tab 2")
        expect(p.locator('.tabbar [role="tab"]').nth(1)).to_have_attribute("aria-selected", "false")
        dialog.get_by_role("button", name="Cancel", exact=True).click()
        expect(dialog).to_have_count(0)
        self.assertEqual(sent("suspend") + sent("resume"), [])
        open_modal("Freeze tab 2", "tab 2")
        p.keyboard.press("Escape")
        expect(dialog).to_have_count(0)
        self.assertEqual(sent("suspend") + sent("resume"), [])
        # Confirm freezes only the clicked background tab's agents.
        open_modal("Freeze tab 2", "tab 2")
        confirm_modal()
        assert_sent("suspend", tab2)
        self.assertEqual(sent("resume"), [])
        expect(p.get_by_role("button", name="Unfreeze tab 2", exact=True)).to_be_visible()
        # Unfreeze applies immediately, with no confirmation.
        p.get_by_role("button", name="Unfreeze tab 2", exact=True).click()
        assert_sent("resume", tab2)
        expect(dialog).to_have_count(0)
        expect(p.get_by_role("button", name="Freeze tab 2", exact=True)).to_be_visible()
        # The Task manager's Freeze tab action uses the same modal.
        p.locator('[aria-label="workspace tools"]').click()
        expect(p.locator(".tools-popover")).to_be_visible()
        p.locator(".tools-popover").get_by_text("Task manager", exact=True).click()
        manager = p.get_by_role("dialog", name="Task manager")
        expect(manager).to_be_visible()
        before = len(sent("suspend"))
        manager.get_by_label("Group by tab").check()
        group = manager.locator(".task-list section").filter(has=p.get_by_text("#4 Review 4", exact=True))
        expect(group).to_have_count(1)
        group.get_by_role("button", name="Freeze tab", exact=True).click()
        expect(dialog).to_be_visible()
        expect(dialog).to_contain_text("tab 2")
        expect(dialog).to_contain_text("3 panes")
        expect(dialog.get_by_role("button", name="Cancel", exact=True)).to_be_focused()
        self.assertEqual(len(sent("suspend")), before)
        confirm_modal()
        assert_sent("suspend", tab2, start=before)
        expect(manager).to_be_visible()
        expect(group.get_by_role("button", name="Unfreeze tab", exact=True)).to_be_focused()
        manager.get_by_role("button", name="close", exact=True).click()
        expect(manager).to_have_count(0)
        # A changed target dismisses the stale modal instead of freezing.
        before = len(sent("suspend"))
        open_modal("Freeze tab 3", "tab 3")
        self.rows[6].update(slot=101)
        self.send_list()
        expect(dialog).to_have_count(0)
        self.assertEqual(len(sent("suspend")), before)
        self.rows[6].update(slot=7)
        self.send_list()
        # A disconnect likewise dismisses it.
        open_modal("Freeze tab 3", "tab 3")
        self.set_offline(True)
        self.sockets[0].close(code=1000, reason="lost control")
        expect(p.get_by_text("daemon disconnected", exact=False)).to_be_visible()
        expect(dialog).to_have_count(0)
        self.assertEqual([n for n in sent("suspend") if n in tab3], [])

    def test_empty_and_reopen(self):
        self.rows = []
        p = self.launch()
        expect(p.get_by_text("No terminal sessions here")).to_be_visible()
        p.get_by_role("button", name="Create session").tap()
        expect(p.get_by_label("Destination tab")).to_have_value("1:1")
        p.go_back()
        p.locator(".pocket-history", has_text="Closed").tap()
        expect(p.get_by_role("dialog", name="Closed panes")).to_be_visible()
        self.sockets[0].send(json.dumps(dict(t="closedSessions", sessions=[
            dict(id="prior", closedAt=1711111111, name="prior-shell", cwd="/home/dev", kind="shell")
        ])))
        p.get_by_role("button", name="Reopen").tap()
        for _ in range(20):
            if any(m["t"] == "reopenClosed" for m in self.sent):
                break
            p.wait_for_timeout(25)
        request, = [m for m in self.sent if m["t"] == "reopenClosed"]
        self.rows.append({**session(1), "name": request["name"], "kind": "shell"})
        self.send_list()
        expect(p.get_by_role("dialog", name="Closed panes")).to_have_count(0)
        expect(p.get_by_text("Reopened in", exact=False)).to_be_visible()

    def test_status_and_screen_sizes(self):
        p = self.launch(1280, 800, False)
        for width in (1440, 1280, 1100, 1024, 821, 320):
            p.set_viewport_size({"width": width, "height": 256 if width == 320 else 700})
            self.assertLessEqual(p.locator(".toolbar").evaluate("e=>e.scrollWidth-e.clientWidth"), 1)
            p.locator('[aria-label="workspace tools"]').click()
            expect(p.locator(".tools-popover")).to_be_in_viewport(ratio=0.95)
            p.keyboard.press("Escape")
        self.sockets[0].send(json.dumps(dict(t="error", msg="Connection test")))
        expect(p.get_by_text("daemon error: Connection test")).to_be_visible()
        p.locator(".banner-details").click()
        expect(p.locator(".banner-details")).to_have_attribute("aria-expanded", "true")

    def test_current_tab_overview(self):
        self.rows = [{**row, "name": f"amber-1-1-{i}-tile{i}"} for i, row in enumerate(self.rows[:8])]
        p = self.launch(320, 568)
        p.get_by_role("button", name="Mosaic", exact=True).tap()
        p.get_by_role("button", name="Panes in this tab").tap()
        expect(p.locator(".drawer-pane")).to_have_count(8)
        p.locator(".drawer-pane").last.tap()
        expect(p.locator(".pocket-focus-head")).to_contain_text("#8")
        p.go_back()
        expect(p.locator(".mobile-bar")).to_be_visible()

    def test_keyboard_picker(self):
        p = self.launch(1440, 900, False)
        p.locator(".pane-picker-open").click()
        for _ in range(17):
            p.keyboard.press("ArrowDown")
        selected = p.get_by_role("option", selected=True)
        expect(selected).to_be_in_viewport(ratio=0.9)
        expect(selected).to_contain_text("#18 Review 18")
        p.keyboard.press("Enter")
        # Receiving a port for another newly mounted pane must not steal input.
        expect(p.locator(".xterm-screen:visible").last).to_contain_text("Ready")
        target = p.locator(".pane.focused .xterm textarea:visible")
        expect(target).to_have_attribute("aria-label", re.compile(r"^Terminal #18 "))
        expect(target).to_be_focused()
        p.keyboard.type("x")
        for _ in range(20):
            if self.inputs:
                break
            p.wait_for_timeout(25)
        self.assertEqual(self.inputs, [b"x"])
        self.assertEqual(self.input_targets, [self.rows[17]["name"]])


if __name__ == "__main__":
    unittest.main()
