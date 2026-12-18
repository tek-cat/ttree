#!/usr/bin/env python3
"""Turn a `tmux capture-pane -e -p` dump into a standalone HTML page.

Used by demo/hero-screenshot.sh, which renders the page to PNG with headless
Chromium. Handles the SGR attributes tmux emits: bold, dim, italic, underline,
reverse, the 16 named colors, the 256-color cube, and truecolor.

    ansi2html.py CAPTURE.txt OUT.html --cols N --rows N
"""

import argparse
import html
import re

# Rose Pine, matching the tmux status colors the hero script sets.
BG = "#191724"
FG = "#e0def4"
PALETTE = [
    "#26233a", "#eb6f92", "#31748f", "#f6c177", "#9ccfd8", "#c4a7e7", "#ebbcba", "#e0def4",
    "#6e6a86", "#eb6f92", "#31748f", "#f6c177", "#9ccfd8", "#c4a7e7", "#ebbcba", "#e0def4",
]


def color256(n):
    if n < 16:
        return PALETTE[n]
    if n < 232:
        n -= 16
        steps = [0, 95, 135, 175, 215, 255]
        r, g, b = steps[n // 36], steps[(n // 6) % 6], steps[n % 6]
        return f"#{r:02x}{g:02x}{b:02x}"
    v = 8 + (n - 232) * 10
    return f"#{v:02x}{v:02x}{v:02x}"


class Style:
    def __init__(self):
        self.reset()

    def reset(self):
        self.fg = self.bg = None
        self.bold = self.dim = self.italic = self.underline = self.reverse = False

    def apply(self, params):
        codes = [int(p) if p else 0 for p in params.split(";")] if params else [0]
        i = 0
        while i < len(codes):
            c = codes[i]
            if c == 0:
                self.reset()
            elif c == 1:
                self.bold = True
            elif c == 2:
                self.dim = True
            elif c == 3:
                self.italic = True
            elif c == 4:
                self.underline = True
            elif c == 7:
                self.reverse = True
            elif c == 22:
                self.bold = self.dim = False
            elif c == 23:
                self.italic = False
            elif c == 24:
                self.underline = False
            elif c == 27:
                self.reverse = False
            elif 30 <= c <= 37:
                self.fg = PALETTE[c - 30]
            elif 90 <= c <= 97:
                self.fg = PALETTE[c - 90 + 8]
            elif 40 <= c <= 47:
                self.bg = PALETTE[c - 40]
            elif 100 <= c <= 107:
                self.bg = PALETTE[c - 100 + 8]
            elif c == 39:
                self.fg = None
            elif c == 49:
                self.bg = None
            elif c in (38, 48) and i + 1 < len(codes):
                if codes[i + 1] == 5 and i + 2 < len(codes):
                    value = color256(codes[i + 2])
                    i += 2
                elif codes[i + 1] == 2 and i + 4 < len(codes):
                    r, g, b = codes[i + 2 : i + 5]
                    value = f"#{r:02x}{g:02x}{b:02x}"
                    i += 4
                else:
                    value = None
                if c == 38:
                    self.fg = value
                else:
                    self.bg = value
            i += 1

    def css(self):
        fg, bg = self.fg or FG, self.bg or BG
        if self.reverse:
            fg, bg = bg, fg
        out = [f"color:{fg}"]
        if bg != BG:
            out.append(f"background:{bg}")
        if self.bold:
            out.append("font-weight:bold")
        if self.dim:
            out.append("opacity:.6")
        if self.italic:
            out.append("font-style:italic")
        if self.underline:
            out.append("text-decoration:underline")
        return ";".join(out)


SGR = re.compile(r"\x1b\[([0-9;]*)m")


def line_html(line, style, cols):
    out, pos, width = [], 0, 0
    for m in SGR.finditer(line):
        text = line[pos : m.start()]
        if text:
            out.append(f'<span style="{style.css()}">{html.escape(text)}</span>')
            width += len(text)
        style.apply(m.group(1))
        pos = m.end()
    text = line[pos:]
    if text:
        out.append(f'<span style="{style.css()}">{html.escape(text)}</span>')
        width += len(text)
    if width < cols:
        out.append(" " * (cols - width))
    return "".join(out)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("capture")
    ap.add_argument("out")
    ap.add_argument("--cols", type=int, required=True)
    ap.add_argument("--rows", type=int, required=True)
    ap.add_argument("--font", default="Hack")
    ap.add_argument("--size", type=float, default=16)
    args = ap.parse_args()

    with open(args.capture, encoding="utf-8", errors="replace") as f:
        lines = f.read().split("\n")[: args.rows]
    style = Style()
    body = "\n".join(line_html(l, style, args.cols) for l in lines)
    page = f"""<!DOCTYPE html>
<html><head><meta charset="utf-8"><style>
html, body {{ margin: 0; background: {BG}; }}
pre {{ margin: 0; padding: 0; font-family: "{args.font}", monospace;
      font-size: {args.size}px; line-height: 1.2; color: {FG};
      font-variant-ligatures: none; }}
</style></head><body><pre>{body}</pre></body></html>
"""
    with open(args.out, "w", encoding="utf-8") as f:
        f.write(page)


if __name__ == "__main__":
    main()
