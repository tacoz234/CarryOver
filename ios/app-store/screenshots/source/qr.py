# Turns the terminal QR code printed by `carryover invite` into an SVG.
#   carryover --config-dir <throwaway folder> init
#   python3 qr.py carryover --config-dir <throwaway folder> invite > qr.svg
# Use a throwaway group only: the code holds the group's key.
import sys, subprocess, re
out = subprocess.run(sys.argv[1:], capture_output=True, text=True).stdout
lines = [re.sub(r'\x1b\[[0-9;]*m', '', l) for l in out.splitlines()]
lines = [l for l in lines if l and set(l) <= set(' █▀▄')]
rows = []
for l in lines:
    top = [c in '█▀' for c in l]; bot = [c in '█▄' for c in l]
    rows += [top, bot]
n = len(rows[0]); rows = rows[:n]
rects = ''.join(f'<rect x="{x}" y="{y}" width="1" height="1"/>' for y, r in enumerate(rows) for x, d in enumerate(r) if d)
print(f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {n} {len(rows)}" shape-rendering="crispEdges"><rect width="{n}" height="{len(rows)}" fill="#fff"/><g fill="#000">{rects}</g></svg>')
