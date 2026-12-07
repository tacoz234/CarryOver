import json, sys, pathlib
from playwright.sync_api import sync_playwright
# Renders the computer app's real window (desktop/src/window.html) with
# sample devices into captures/. Needs a QR code SVG of a throwaway test
# group, made with qr.py.
#   python3 desktop.py <window.html> <qr.svg>
S = pathlib.Path(__file__).resolve().parent/'captures'
html = pathlib.Path(sys.argv[1]).read_text()
qr = pathlib.Path(sys.argv[2]).read_text()
state = {"version": "0.4.1", "name": "Home Mac", "paused": False, "login": True, "autoUpdate": True,
  "activity": "Received text from iPhone · just now", "historyVersion": 1,
  "update": {"state": "current"},
  "devices": [
    {"id": "a", "name": "iPhone", "connected": True, "via": None, "ago": None},
    {"id": "b", "name": "Work PC", "connected": True, "via": None, "ago": None},
    {"id": "c", "name": "iPad", "connected": False, "via": None, "ago": "1 hr ago"},
    {"id": "d", "name": "Studio Laptop", "connected": True, "via": None, "ago": None},
  ]}
with sync_playwright() as p:
    b = p.chromium.launch(executable_path="/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")
    for scheme in ["light"]:
        pg = b.new_page(viewport={"width": 760, "height": 540}, device_scale_factor=3, color_scheme=scheme)
        pg.add_init_script("window.ipc = {postMessage(){}};")
        pg.set_content(html)
        pg.evaluate("([s, qr]) => { render(s); setHistory([]); setInvite(qr, 'carryover://join?code=…'); }", [state, qr])
        pg.screenshot(path=str(S/'desktop-devices.png'))
        pg.evaluate("() => { show('add'); document.getElementById('show-qr').click(); }")
        pg.screenshot(path=str(S/'desktop-add.png'))
    b.close()
