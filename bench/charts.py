#!/usr/bin/env python3
"""Charts of a bench/compare.py run, as SVG, for BENCHMARKS.md.

    python3 -I bench/charts.py bench/results/2026-12-08-c4ac8ad.json bench/charts

Every bar starts at zero and carries its number; every value is the median
of the run's repeats (the loss chart shows every redraw of every repeat).
No plotting library: the charts are a few rectangles and lines.
"""

import json
import statistics
import sys
from decimal import ROUND_HALF_UP, Decimal
from xml.sax.saxutils import escape

MOSH = "#9aa3ad"
ROSH = "#e8590c"
INK = "#1f2933"
SOFT = "#52606d"
GRID = "#e4e7eb"
FONT = "font-family=\"-apple-system, 'Segoe UI', Helvetica, Arial, sans-serif\""


def median(runs, key):
    return statistics.median(r[key] for r in runs)


def mean(runs, key):
    return statistics.mean(r[key] for r in runs)


def number(v):
    """A value as it reads best: 0.43, 1.4, 89.8, 273 (halves round up)."""
    places = 0 if v >= 100 else 1 if v >= 1 else 2
    q = Decimal(repr(v)).quantize(Decimal(1).scaleb(-places), rounding=ROUND_HALF_UP)
    return format(q.normalize(), "f")


class Svg:
    def __init__(self, width, height, title, subtitle):
        self.width, self.height = width, height
        self.parts = [
            f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {width} {height}" '
            f'width="{width}" height="{height}" role="img" aria-label="{escape(title)}">',
            f'<rect width="{width}" height="{height}" rx="10" fill="#ffffff"/>',
        ]
        self.text(28, 38, title, size=19, weight=700)
        self.text(28, 60, subtitle, size=13, fill=SOFT)

    def text(self, x, y, s, size=13, fill=INK, weight=400, anchor="start"):
        self.parts.append(
            f'<text x="{x:.1f}" y="{y:.1f}" {FONT} font-size="{size}" font-weight="{weight}" '
            f'fill="{fill}" text-anchor="{anchor}">{escape(s)}</text>')

    def rect(self, x, y, w, h, fill, rx=3):
        self.parts.append(
            f'<rect x="{x:.1f}" y="{y:.1f}" width="{max(w, 0):.1f}" height="{h:.1f}" rx="{rx}" fill="{fill}"/>')

    def line(self, x1, y1, x2, y2, stroke=GRID, width=1, dash=None):
        extra = f' stroke-dasharray="{dash}"' if dash else ""
        self.parts.append(
            f'<line x1="{x1:.1f}" y1="{y1:.1f}" x2="{x2:.1f}" y2="{y2:.1f}" stroke="{stroke}" '
            f'stroke-width="{width}"{extra}/>')

    def path(self, points, stroke, width=2.5):
        d = "M" + " L".join(f"{x:.1f},{y:.1f}" for x, y in points)
        self.parts.append(
            f'<path d="{d}" fill="none" stroke="{stroke}" stroke-width="{width}" '
            f'stroke-linejoin="round" stroke-linecap="round"/>')

    def legend(self, x, y):
        for name, color in (("mosh 1.4", MOSH), ("rosh", ROSH)):
            self.rect(x, y - 10, 12, 12, color)
            self.text(x + 18, y, name, fill=SOFT)
            x += 96

    def save(self, path):
        with open(path, "w") as fh:
            fh.write("\n".join(self.parts + ["</svg>"]) + "\n")


def pairs(path, title, subtitle, rows):
    """Rows of two bars, mosh over rosh, each row on its own scale from
    zero (the rows measure different things); the gain at the right."""
    left, top, row_h = 28, 96, 86
    svg = Svg(860, top + row_h * len(rows) + 10, title, subtitle)
    svg.legend(svg.width - 220, 38)
    # Room at the right for a bar's number and the gain.
    bar_w = svg.width - left - 230 - 210
    for i, (label, note, mosh, rosh, unit) in enumerate(rows):
        y = top + i * row_h
        svg.text(left, y + 20, label, size=14, weight=600)
        svg.text(left, y + 38, note, size=12, fill=SOFT)
        x0 = left + 230
        scale = bar_w / max(mosh, rosh)
        for j, (value, color) in enumerate(((mosh, MOSH), (rosh, ROSH))):
            by = y + 6 + j * 24
            svg.rect(x0, by, value * scale, 19, color)
            svg.text(x0 + value * scale + 8, by + 14, f"{number(value)} {unit}",
                     size=13, weight=600 if color == ROSH else 400)
        gain = mosh / rosh
        svg.text(svg.width - 28, y + 36,
                 f"{gain:.1f}x" if gain >= 1.15 else f"{(1 - rosh / mosh) * 100:.0f}% less",
                 size=22, weight=700, fill=ROSH, anchor="end")
        if i:
            svg.line(left, y - 12, svg.width - 28, y - 12)
    svg.save(path)


def shares(path, title, subtitle, rows):
    """rosh as a share of mosh (mosh is the full width)."""
    left, top, row_h = 28, 96, 46
    svg = Svg(860, top + row_h * len(rows) + 34, title, subtitle)
    svg.legend(svg.width - 220, 38)
    x0, bar_w = left + 250, svg.width - left - 250 - 150
    for i, (label, mosh, rosh, unit) in enumerate(rows):
        y = top + i * row_h
        svg.text(left, y + 20, label, size=14, weight=600)
        svg.rect(x0, y + 4, bar_w, 24, GRID)
        svg.rect(x0, y + 4, bar_w * rosh / mosh, 24, ROSH)
        svg.text(x0 + bar_w * rosh / mosh + 8, y + 21, f"{rosh / mosh * 100:.0f}%",
                 size=14, weight=700)
        svg.text(svg.width - 28, y + 21, f"{number(rosh)} vs {number(mosh)} {unit}",
                 size=12, fill=SOFT, anchor="end")
    y = top + row_h * len(rows) + 8
    svg.line(x0 + bar_w, top - 4, x0 + bar_w, y - 14, stroke=MOSH, width=1.5, dash="4 3")
    svg.text(x0 + bar_w, y + 2, "mosh = 100%", size=12, fill=SOFT, anchor="end")
    svg.save(path)


def distribution(path, title, subtitle, mosh, rosh, x_max, x_label):
    """How many of the samples were done within each time: every sample
    of both tools, nothing summarized away."""
    left, top, w, h = 70, 112, 740, 300
    svg = Svg(860, top + h + 70, title, subtitle)
    svg.legend(svg.width - 220, 38)
    for pct in (0, 25, 50, 75, 100):
        y = top + h - h * pct / 100
        svg.line(left, y, left + w, y)
        svg.text(left - 10, y + 4, f"{pct}%", size=12, fill=SOFT, anchor="end")
    ticks = [i * x_max / 8 for i in range(9)]
    for t in ticks:
        x = left + w * t / x_max
        svg.line(x, top + h, x, top + h + 5, stroke=SOFT)
        svg.text(x, top + h + 20, number(t) if t else "0", size=12, fill=SOFT, anchor="middle")
    svg.text(left + w / 2, top + h + 46, x_label, size=13, fill=SOFT, anchor="middle")
    svg.text(left - 42, top - 16, "share of redraws on screen", size=12, fill=SOFT)

    def steps(values):
        values = sorted(values)
        points = [(left, top + h)]
        for i, v in enumerate(values):
            x = left + w * min(v, x_max) / x_max
            points.append((x, top + h - h * i / len(values)))
            points.append((x, top + h - h * (i + 1) / len(values)))
        points.append((left + w, top))
        return points

    svg.path(steps(mosh), MOSH)
    svg.path(steps(rosh), ROSH, width=3)
    for values, color, dy in ((mosh, SOFT, 0), (rosh, ROSH, 22)):
        done = sorted(values)
        p90 = done[int(len(done) * 0.9)]
        name = "rosh" if color == ROSH else "mosh"
        svg.text(left + w - 6, top + h - 60 + dy,
                 f"{name}: 9 in 10 within {number(p90)} s, slowest {number(done[-1])} s",
                 size=13, weight=700 if color == ROSH else 400, fill=color, anchor="end")
    svg.save(path)


def main():
    results_path, out = sys.argv[1], sys.argv[2]
    with open(results_path) as fh:
        r = json.load(fh)
    m = lambda w, k: median(r[w]["mosh"], k)  # noqa: E731
    o = lambda w, k: median(r[w]["rosh"], k)  # noqa: E731

    pairs(f"{out}/typing.svg",
          "A keystroke's echo comes back sooner",
          "Time from pressing a key to seeing it, local echo off. Each row on its own scale.",
          [
              ("Fast link", "typical keystroke (median)",
               m("typing", "echo_ms_median"), o("typing", "echo_ms_median"), "ms"),
              ("80 ms link", "typical keystroke (median)",
               m("typing_far", "echo_ms_median"), o("typing_far", "echo_ms_median"), "ms"),
              ("80 ms link losing 10%", "slow keystrokes (95th percentile)",
               m("typing_lossy", "echo_ms_p95"), o("typing_lossy", "echo_ms_p95"), "ms"),
          ])

    pairs(f"{out}/speed.svg",
          "Faster to start, faster through a flood of output",
          "Each row on its own scale.",
          [
              ("Startup", "connect to first screen, 40 ms link",
               m("startup", "ms"), o("startup", "ms"), "ms"),
              ("Output flood", "a million lines: time to the last one",
               m("flood", "seconds"), o("flood", "seconds"), "s"),
              ("Output flood", "server CPU time",
               m("flood", "server_cpu_s"), o("flood", "server_cpu_s"), "s"),
          ])

    shares(f"{out}/bytes.svg",
           "The same work in fewer bytes",
           "Bytes on the wire, IP and UDP headers included, as a share of mosh's.",
           [
               ("A keystroke and its echo",
                m("typing", "up_bytes_per_key") + m("typing", "down_bytes_per_key"),
                o("typing", "up_bytes_per_key") + o("typing", "down_bytes_per_key"), "bytes"),
               ("Full-screen redraws (htop-like)",
                m("redraw", "down_kbytes"), o("redraw", "down_kbytes"), "kB"),
               ("Paging through a file",
                m("paging", "down_kbytes"), o("paging", "down_kbytes"), "kB"),
               # Each repeat is 8 other patterns of loss: all 24, not the
               # middle repeat.
               ("Redraws on a link losing 10%",
                mean(r["lossy"]["mosh"], "down_kbytes_per_pattern"),
                mean(r["lossy"]["rosh"], "down_kbytes_per_pattern"), "kB"),
               ("A minute of nothing happening",
                m("idle", "bytes_per_min") / 1000, o("idle", "bytes_per_min") / 1000, "kB"),
           ])

    frames = lambda tool: [t for run in r["lossy"][tool] for t in run["frame_s"]]  # noqa: E731
    distribution(f"{out}/lossy.svg",
                 "On a link losing 10% of packets, the screen keeps up",
                 f"Time to draw a full-screen redraw: all {len(frames('rosh'))} redraws of the run, "
                 "over 24 patterns of loss.",
                 frames("mosh"), frames("rosh"), 1.6, "seconds until the redraw is on screen")


if __name__ == "__main__":
    main()
