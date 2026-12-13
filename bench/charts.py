#!/usr/bin/env python3
"""Charts of a bench/run.sh run, as TikZ, for BENCHMARKS.md.

    python3 -I bench/charts.py bench/results/RUN bench/charts

writes one .tex per chart (standalone TikZ and pgfplots: they can go into
a paper as they are) and, if pdflatex and pdftocairo are on PATH, the .svg
of each for the web:

    nix shell --impure --expr 'with import <nixpkgs> {}; [
      (texliveSmall.withPackages (ps: [ ps.pgfplots ps.standalone ])) poppler-utils ]' \\
      -c python3 -I bench/charts.py bench/results/RUN bench/charts

RUN holds what bench/run.sh leaves: core.json and, for the charts of the
other suites, mosh.json, network.json, streams.json and the two
predictbench logs.

Every bar starts at zero and carries its number; every value is the median
of the run's repeats (the loss chart shows every redraw of every repeat).
"""

import json
import os
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
from decimal import ROUND_HALF_UP, Decimal

PREAMBLE = r"""\documentclass[tikz,border=0pt]{standalone}
\usepackage[T1]{fontenc}
\usepackage{lmodern}
\usepackage{textcomp}
\usepackage{pgfplots}
\pgfplotsset{compat=1.18}
\usetikzlibrary{backgrounds}
% On white, whatever the page behind is: without it the charts are dark
% text on nothing, unreadable on a dark page.
\tikzset{chart/.style={show background rectangle, inner frame sep=16pt,
  background rectangle/.style={fill=white, rounded corners=6pt}}}
\definecolor{mosh}{RGB}{154,163,173}
\definecolor{rosh}{RGB}{232,89,12}
\definecolor{soft}{RGB}{82,96,109}
\definecolor{rule}{RGB}{214,219,224}
\begin{document}
"""


def number(v):
    """A value as it reads best: 0.43, 1.4, 89.8, 273 (halves round up)."""
    places = 0 if v >= 100 else 1 if v >= 1 else 2
    q = Decimal(repr(v)).quantize(Decimal(1).scaleb(-places), rounding=ROUND_HALF_UP)
    return format(q.normalize(), "f")


def tex(s):
    """`s` as LaTeX text."""
    for a, b in (("\\", r"\textbackslash{}"), ("%", r"\%"), ("&", r"\&"), ("#", r"\#"),
                 ("_", r"\_"), ("$", r"\$"), ("µ", r"\textmu{}")):
        s = s.replace(a, b)
    return s


def heading(title, subtitle, width, first="mosh"):
    """The title, what is measured, and which colour is which."""
    return rf"""\begin{{tikzpicture}}[chart,x=1cm,y=1cm]
\node[anchor=north west,inner sep=0,font=\large\bfseries] at (0,0) {{{tex(title)}}};
\node[anchor=north west,inner sep=0,font=\small,text=soft,text width={width}cm] at (0,-0.62) {{{tex(subtitle)}}};
\node[anchor=north east,inner sep=0,font=\small] at ({width},-0.02)
  {{\tikz\fill[mosh] (0,0) rectangle (0.28,0.28);\; {tex(first)}\quad
    \tikz\fill[rosh] (0,0) rectangle (0.28,0.28);\; rosh}};
"""


def pairs(title, subtitle, rows, first="mosh", gain=None):
    """Rows of two bars, mosh (or `first`) over rosh, each row on its own
    scale from zero (the rows measure different things); the gain at the
    right, or what `gain` makes of the two values."""
    width, x0, bar_w, row_h = 16.0, 5.3, 6.6, 1.55
    out = [heading(title, subtitle, width, first)]
    for i, (label, note, mosh, rosh, unit) in enumerate(rows):
        y = -1.9 - i * row_h
        if i:
            out.append(rf"\draw[rule] (0,{y + 0.42:.2f}) -- ({width},{y + 0.42:.2f});")
        out.append(rf"\node[anchor=west,inner sep=0,font=\bfseries] at (0,{y:.2f}) {{{tex(label)}}};")
        out.append(rf"\node[anchor=west,inner sep=0,font=\small,text=soft] at (0,{y - 0.45:.2f}) {{{tex(note)}}};")
        scale = bar_w / max(mosh, rosh)
        for j, (value, color) in enumerate(((mosh, "mosh"), (rosh, "rosh"))):
            by = y + 0.18 - j * 0.5
            bold = r"\bfseries" if color == "rosh" else ""
            out.append(rf"\fill[{color}] ({x0},{by - 0.4:.2f}) rectangle ({x0 + value * scale:.3f},{by:.2f});")
            out.append(rf"\node[anchor=west,inner sep=0,font=\small{bold}] at ({x0 + value * scale + 0.15:.3f},{by - 0.2:.2f})"
                       rf" {{{number(value)}\,{tex(unit)}}};")
        ratio = mosh / rosh
        said = (gain(mosh, rosh) if gain
                else rf"{ratio:.1f}$\times$" if ratio >= 1.15
                else rf"{(1 - rosh / mosh) * 100:.0f}\% less" if ratio >= 1.005
                else "level" if ratio > 0.995
                else rf"{(rosh / mosh - 1) * 100:.0f}\% more")
        color = "rosh" if gain or ratio >= 1.005 else "soft"
        out.append(rf"\node[anchor=east,inner sep=0,font=\Large\bfseries,text={color}] at ({width},{y - 0.22:.2f}) {{{said}}};")
    out.append(r"\end{tikzpicture}")
    return "\n".join(out)


def shares(title, subtitle, rows):
    """rosh as a share of mosh (mosh is the full width)."""
    width, x0, bar_w, row_h = 16.0, 6.1, 5.9, 0.85
    out = [heading(title, subtitle, width)]
    top = -1.75
    for i, (label, mosh, rosh, unit) in enumerate(rows):
        y = top - i * row_h
        share = rosh / mosh
        out.append(rf"\node[anchor=west,inner sep=0,font=\bfseries] at (0,{y - 0.22:.2f}) {{{tex(label)}}};")
        out.append(rf"\fill[rule] ({x0},{y - 0.44:.2f}) rectangle ({x0 + bar_w},{y:.2f});")
        out.append(rf"\fill[rosh] ({x0},{y - 0.44:.2f}) rectangle ({x0 + bar_w * share:.3f},{y:.2f});")
        out.append(rf"\node[anchor=west,inner sep=0,font=\bfseries] at ({x0 + bar_w * share + 0.15:.3f},{y - 0.22:.2f})"
                   rf" {{{share * 100:.0f}\%}};")
        out.append(rf"\node[anchor=east,inner sep=0,font=\small,text=soft] at ({width},{y - 0.22:.2f})"
                   rf" {{{number(rosh)} vs {number(mosh)}\,{tex(unit)}}};")
    bottom = top - len(rows) * row_h + 0.2
    out.append(rf"\draw[mosh,dashed,thick] ({x0 + bar_w},{top + 0.15:.2f}) -- ({x0 + bar_w},{bottom:.2f});")
    out.append(rf"\node[anchor=north east,inner sep=0,font=\small,text=soft] at ({x0 + bar_w},{bottom - 0.1:.2f}) {{mosh = 100\%}};")
    out.append(r"\end{tikzpicture}")
    return "\n".join(out)


def distribution(title, subtitle, mosh, rosh, x_max, x_label):
    """How many of the samples were done within each time: every sample
    of both tools, nothing summarized away."""
    def steps(values):
        values = sorted(values)
        points = ["(0,0)"] + [f"({min(v, x_max):.3f},{(i + 1) * 100 / len(values):.2f})"
                               for i, v in enumerate(values)] + [f"({x_max},100)"]
        return " ".join(points)

    def said(name, values):
        done = sorted(values)
        return (f"{name}: 9 in 10 within {number(done[int(len(done) * 0.9)])} s, "
                f"slowest {number(done[-1])} s")

    return rf"""\begin{{tikzpicture}}[chart]
\begin{{axis}}[
  width=16cm, height=8.2cm,
  xmin=0, xmax={x_max}, ymin=0, ymax=104,
  xlabel={{{tex(x_label)}}}, ylabel={{share of redraws on screen}},
  ytick={{0,25,50,75,100}}, yticklabel={{\pgfmathprintnumber{{\tick}}\%}},
  ymajorgrids, grid style={{rule}}, axis lines=left, axis line style={{soft}},
  tick style={{soft}}, tick label style={{font=\small}}, label style={{font=\small}},
  legend style={{draw=none, fill=none, font=\small, at={{(0.99,0.27)}}, anchor=south east,
                 legend columns=2, /tikz/every even column/.append style={{column sep=1em}}}},
  clip=false,
]
\node[anchor=south west,inner sep=0,font=\large\bfseries] at (rel axis cs:-0.085,1.17) {{{tex(title)}}};
\node[anchor=south west,inner sep=0,font=\small,text=soft] at (rel axis cs:-0.085,1.08) {{{tex(subtitle)}}};
\addplot[const plot, mosh, line width=1.4pt] coordinates {{{steps(mosh)}}};
\addlegendentry{{mosh}}
\addplot[const plot, rosh, line width=1.8pt] coordinates {{{steps(rosh)}}};
\addlegendentry{{rosh}}
\node[anchor=south east,font=\small,text=soft] at (rel axis cs:0.99,0.16) {{{tex(said("mosh", mosh))}}};
\node[anchor=south east,font=\small\bfseries,text=rosh] at (rel axis cs:0.99,0.07) {{{tex(said("rosh", rosh))}}};
\end{{axis}}
\end{{tikzpicture}}"""


def write(out, name, picture):
    """The chart's .tex, and its .svg where LaTeX is at hand."""
    path = os.path.join(out, name + ".tex")
    with open(path, "w") as fh:
        fh.write(PREAMBLE + picture + "\n\\end{document}\n")
    if not (shutil.which("pdflatex") and shutil.which("pdftocairo")):
        return
    with tempfile.TemporaryDirectory() as tmp:
        done = subprocess.run(
            ["pdflatex", "-interaction=nonstopmode", "-halt-on-error", "-output-directory", tmp, path],
            capture_output=True, text=True)
        if done.returncode:
            sys.exit(f"{path}:\n{done.stdout[-2000:]}")
        subprocess.run(["pdftocairo", "-svg", os.path.join(tmp, name + ".pdf"),
                        os.path.join(out, name + ".svg")], check=True)


def load(run, name):
    try:
        with open(os.path.join(run, name + ".json")) as fh:
            return json.load(fh)
    except FileNotFoundError:
        return {}


def median(runs, key):
    return statistics.median(r[key] for r in runs)


def mean(runs, key):
    return statistics.mean(r[key] for r in runs)


def nested(results, workload, tool, key, part):
    """The median over repeats of a value inside a value: echo_ms.p95."""
    return statistics.median(r[key][part] for r in results[workload][tool])


def per_keystroke_us(run, tool):
    """Microseconds per keystroke from a predictbench log: the best of its
    runs (the others had more of the machine against them)."""
    with open(os.path.join(run, f"predictbench-{tool}.log")) as fh:
        text = fh.read()
    each = [float(x) for x in re.findall(r"\(([\d.]+) us each", text)]
    total = [float(x) * 10 for x in re.findall(r"100000 keystrokes[^:]*: ([\d.]+) s", text)]
    return min(each or total)


def more(run, out):
    """The charts of the other suites, for what of them `run` has."""
    tests, net, streams = load(run, "mosh"), load(run, "network"), load(run, "streams")
    if tests and os.path.exists(os.path.join(run, "predictbench-mosh.log")):
        write(out, "mosh-tests", pairs(
            "Ahead on mosh's own tests",
            "mosh's benchmark program and the mosh paper's loss test (29% lost each way).",
            [
                ("mosh's benchmark", "client work per keystroke",
                 per_keystroke_us(run, "mosh"), per_keystroke_us(run, "rosh"), "µs"),
                ("The paper's loss test", "typical keystroke (median)",
                 nested(tests, "typing_loss29", "mosh", "response_ms", "median"),
                 nested(tests, "typing_loss29", "rosh", "response_ms", "median"), "ms"),
                ("The paper's loss test", "slow keystrokes (95th percentile)",
                 nested(tests, "typing_loss29", "mosh", "response_ms", "p95"),
                 nested(tests, "typing_loss29", "rosh", "response_ms", "p95"), "ms"),
            ]))
    if net:
        e = lambda w, tool, part: nested(net, w, tool, "echo_ms", part)  # noqa: E731
        write(out, "cellular", pairs(
            "Typing over a phone's connection",
            "Time from pressing a key to seeing the server's response on links that fade like radio. "
            "Each row on its own scale.",
            [
                ("Good LTE", "typical keystroke (median)",
                 e("typing_lte", "mosh", "median"), e("typing_lte", "rosh", "median"), "ms"),
                ("Good LTE", "slow keystrokes (95th percentile)",
                 e("typing_lte", "mosh", "p95"), e("typing_lte", "rosh", "p95"), "ms"),
                ("Two bars", "typical keystroke (median)",
                 e("typing_bad", "mosh", "median"), e("typing_bad", "rosh", "median"), "ms"),
            ]))
    if streams:
        a = lambda w, part: nested(streams, w, "rosh", "arrives_ms", part)  # noqa: E731
        # What the link itself takes, one way: its delay and half its
        # jitter (compare.py's LINKS).
        write(out, "audio", pairs(
            "Audio arrives as fast as the link can carry it",
            "60 ms frames of speech through a forwarded connection: when the typical frame arrives.",
            [
                ("Good LTE", "60 to 100 ms round trip, short fades",
                 40, a("codec_up_lte", "median"), "ms"),
                ("Two bars", "300 to 600 ms round trip, fades",
                 225, a("codec_up_bad", "median"), "ms"),
            ],
            first="the link's own delay",
            gain=lambda link, rosh: rf"+{number(max(rosh - link, 0))}\,ms"))


def main():
    run, out = sys.argv[1], sys.argv[2]
    more(run, out)
    r = load(run, "core")
    if not r:
        return
    m = lambda w, k: median(r[w]["mosh"], k)  # noqa: E731
    o = lambda w, k: median(r[w]["rosh"], k)  # noqa: E731

    write(out, "typing", pairs(
        "The server responds to keystrokes sooner",
        "Time from pressing a key to seeing the server's response. Each row on its own scale.",
        [
            ("Fast link", "typical keystroke (median)",
             m("typing", "echo_ms_median"), o("typing", "echo_ms_median"), "ms"),
            ("80 ms link", "typical keystroke (median)",
             m("typing_far", "echo_ms_median"), o("typing_far", "echo_ms_median"), "ms"),
            ("80 ms link losing 10%", "slow keystrokes (95th percentile)",
             m("typing_lossy", "echo_ms_p95"), o("typing_lossy", "echo_ms_p95"), "ms"),
        ]))

    write(out, "speed", pairs(
        "Faster to start, faster through a flood of output",
        "Each row on its own scale.",
        [
            ("Startup", "connect to first screen, 40 ms link",
             m("startup", "ms"), o("startup", "ms"), "ms"),
            ("Output flood", "a million lines: time to the last one",
             m("flood", "seconds"), o("flood", "seconds"), "s"),
            ("Output flood", "server CPU time",
             m("flood", "server_cpu_s"), o("flood", "server_cpu_s"), "s"),
        ]))

    write(out, "bytes", shares(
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
        ]))

    frames = lambda tool: [t for run_ in r["lossy"][tool] for t in run_["frame_s"]]  # noqa: E731
    write(out, "lossy", distribution(
        "On a link losing 10% of packets, the screen keeps up",
        f"Time to draw a full-screen redraw: all {len(frames('rosh'))} redraws of the run, "
        "over 24 patterns of loss.",
        frames("mosh"), frames("rosh"), 1.6, "seconds until the redraw is on screen"))


if __name__ == "__main__":
    main()
