import sys, pathlib
from playwright.sync_api import sync_playwright
# Renders slides.html into the App Store screenshots in ../en-US.
#   python3 make.py [iphone-6.9 iphone-medium ipad-13]
from PIL import Image
S = pathlib.Path(__file__).resolve().parent; out = S.parent/'en-US'

sizes = {"iphone-6.9": (1320, 2868, "captures/iphone-copied.png"),
         "iphone-medium": (1206, 2622, "captures/iphone-copied.png"),
         "ipad-13": (2064, 2752, "captures/ipad-copied.png")}
names = {1: "copy-here", 2: "ready-here", 3: "add-device", 4: "computers", 5: "private"}
only = sys.argv[1:] or list(sizes)
with sync_playwright() as p:
    b = p.chromium.launch(executable_path="/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")
    for key in only:
        w, h, shot = sizes[key]
        pg = b.new_page(viewport={"width": w, "height": h}, device_scale_factor=1)
        for n, name in names.items():
            device = "ipad" if key.startswith("ipad") else "iphone"
            pg.goto(f"file://{S}/slides.html?slide={n}&device={device}&screenshot={shot}")
            pg.wait_for_timeout(150)
            path = out/f"{key}-0{n}-{name}.png"
            pg.screenshot(path=str(path))
            # App Store Connect rejects screenshots with an alpha channel.
            Image.open(path).convert("RGB").save(path)
        pg.close()
    b.close()
