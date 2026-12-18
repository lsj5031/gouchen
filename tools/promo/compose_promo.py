#!/usr/bin/env python3
"""Compose the gouchen promo video from the captured real CLI output.

The terminal text comes from tools/promo/capture.json, written by
capture_promo.py from real `gc import`, `gc jobs run`, `gc query` and
`gc show` runs on the demo notes. This script only styles and animates those
lines in the site's INK palette; it never adds or changes output text.

Outputs (default: site/assets/video/):
    gouchen-promo.mp4       H.264, yuv420p, 1920x1080, 30 fps, faststart, silent
    gouchen-promo.webm      VP9 fallback
    gouchen-promo-poster.png

    python tools/promo/compose_promo.py
    python tools/promo/compose_promo.py --preview   # contact sheet only
"""
import argparse
import json
import math
import os
import shutil
import subprocess
import sys
import tempfile

import numpy as np
from PIL import Image, ImageDraw, ImageFilter, ImageFont

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.normpath(os.path.join(HERE, "..", ".."))
FONTS = os.path.join(HERE, "fonts")
DEFAULT_OUT = os.path.join(ROOT, "site", "assets", "video")

W, H, FPS = 1920, 1080, 30
OVERLAP = 0.35

PAPER = (250, 248, 243)
PAPER_SUNK = (243, 239, 229)
INK = (22, 21, 15)
MUTED = (107, 103, 92)
FAINT = (154, 148, 132)
RULE = (217, 211, 196)
ACCENT = (192, 52, 29)
ACCENT_DARK = (240, 98, 63)
TERM_BG = (22, 21, 15)
TERM_FG = (240, 236, 224)
TERM_DIM = (156, 151, 137)
TERM_FAINT = (122, 117, 102)
TERM_ACCENT = (240, 98, 63)
TERM_SCORE = (224, 178, 116)
TERM_RULE = (46, 43, 35)

HEADER_H = 50
PAD_X = 34
PAD_TOP = 20
PAD_BOTTOM = 16

# --------------------------------------------------------------------------
# fonts


def _font(name, size, axes=None):
    path = os.path.join(FONTS, name)
    f = ImageFont.truetype(path, size)
    if axes:
        try:
            names = {a["name"]: i for i, a in enumerate(f.get_variation_axes())}
            vals = [a["default"] for a in f.get_variation_axes()]
            for key, value in axes.items():
                if key in names:
                    vals[names[key]] = value
            f.set_variation_by_axes(vals)
        except Exception:
            pass
    return f


def serif(size, weight=500, opsz=48):
    return _font("Newsreader.ttf", size, {"wght": weight, "opsz": opsz})


def sans(size, weight=400):
    return _font("IBMPlexSans.ttf", size, {"wght": weight, "wdth": 100})


def mono(size, weight="regular"):
    name = {
        "regular": "IBMPlexMono-Regular.ttf",
        "medium": "IBMPlexMono-Medium.ttf",
        "semibold": "IBMPlexMono-SemiBold.ttf",
    }[weight]
    return _font(name, size)


def han_serif(size, weight=650):
    return _font("NotoSerifSC-Subset.ttf", size, {"wght": weight})


def han_sans(size, weight=400):
    return _font("NotoSansSC-Subset.ttf", size, {"wght": weight})


# --------------------------------------------------------------------------
# helpers


def ease(t):
    t = max(0.0, min(1.0, t))
    return t * t * (3 - 2 * t)


def ease_out(t):
    t = max(0.0, min(1.0, t))
    return 1 - (1 - t) ** 3


def clamp(v, lo, hi):
    return max(lo, min(hi, v))


def spaced_width(text, fnt, spacing):
    return sum(fnt.getlength(ch) for ch in text) + spacing * max(0, len(text) - 1)


def draw_spaced(draw, xy, text, fnt, fill, spacing=2.0):
    x, y = xy
    for ch in text:
        draw.text((x, y), ch, font=fnt, fill=fill)
        x += fnt.getlength(ch) + spacing


def is_cjk(ch):
    return ord(ch) >= 0x2E80


def mixed_width(text, ascii_font, cjk_font):
    return sum((cjk_font if is_cjk(ch) else ascii_font).getlength(ch) for ch in text)


def draw_mixed(draw, xy, text, ascii_font, cjk_font, fill):
    x, y = xy
    for ch in text:
        f = cjk_font if is_cjk(ch) else ascii_font
        draw.text((x, y), ch, font=f, fill=fill)
        x += f.getlength(ch)


def mixed_runs(text, latin_font, cjk_font, fill):
    """Split text into (segment, font) runs so Latin kerning is kept."""
    runs = []
    for ch in text:
        f = cjk_font if is_cjk(ch) else latin_font
        if runs and runs[-1][1] is f:
            runs[-1] = (runs[-1][0] + ch, f)
        else:
            runs.append((ch, f))
    return runs


def draw_mixed_runs(draw, xy, text, latin_font, cjk_font, fill):
    x, y = xy
    for seg, f in mixed_runs(text, latin_font, cjk_font, fill):
        draw.text((x, y), seg, font=f, fill=fill)
        x += f.getlength(seg)
    return x


def mixed_spaced_width(text, latin_font, cjk_font, spacing):
    total = 0.0
    for ch in text:
        f = cjk_font if is_cjk(ch) else latin_font
        total += f.getlength(ch)
    if len(text) > 1:
        total += spacing * (len(text) - 1)
    return total


def draw_mixed_spaced(draw, xy, text, latin_font, cjk_font, fill, spacing=2.0):
    x, y = xy
    for ch in text:
        f = cjk_font if is_cjk(ch) else latin_font
        draw.text((x, y), ch, font=f, fill=fill)
        x += f.getlength(ch) + spacing
    return x


def wrap_mixed(text, ascii_font, cjk_font, max_width, cont_indent=""):
    """Wrap by pixel width; return list of (line, is_continuation)."""
    if text == "":
        return [("", False)]
    out = []
    rest = text
    first = True
    while rest:
        avail = max_width if first else max_width - mixed_width(cont_indent, ascii_font, cjk_font)
        if mixed_width(rest, ascii_font, cjk_font) <= avail:
            out.append((rest if first else cont_indent + rest, not first))
            break
        width = 0.0
        cut = 0
        last_space = -1
        for i, ch in enumerate(rest):
            f = cjk_font if is_cjk(ch) else ascii_font
            w = f.getlength(ch)
            if width + w > avail and i > 0:
                break
            width += w
            cut = i + 1
            if ch == " ":
                last_space = i
        if last_space > 2 and not is_cjk(rest[0]):
            cut = last_space
        piece = rest[:cut].rstrip()
        out.append((piece if first else cont_indent + piece, not first))
        rest = rest[cut:].lstrip() if not is_cjk(rest[0]) else rest[cut:]
        first = False
    return out


def rounded_mask(w, h, radius):
    mask = Image.new("L", (w, h), 0)
    ImageDraw.Draw(mask).rounded_rectangle([0, 0, w - 1, h - 1], radius=radius, fill=255)
    return mask


def make_paper():
    rng = np.random.default_rng(11)
    base = np.array(PAPER, dtype=np.float32)
    noise = rng.normal(0, 1.35, (H, W, 1)).astype(np.float32)
    y, x = np.mgrid[0:H, 0:W].astype(np.float32)
    v = np.exp(-(((x - W * 0.45) / (W * 0.72)) ** 2 + ((y - H * 0.42) / (H * 0.68)) ** 2))
    arr = base[None, None, :] + noise + (v[..., None] - 0.62) * 4.0
    # A very faint long fibre every few rows, like laid paper.
    fibre = (np.sin(y * 0.9 + np.sin(x * 0.002) * 2.0) * 0.7)
    arr += fibre[..., None]
    return Image.fromarray(np.clip(arr, 0, 255).astype(np.uint8), "RGB")


# --------------------------------------------------------------------------
# rich terminal lines

# A span is (text, colour, weight), weight in {regular, medium, semibold, han}


def rich_width(spans, labels, size):
    total = 0.0
    f_ascii = mono(size, "regular")
    f_cjk = han_sans(size)
    for text, _fill, _weight in spans:
        total += mixed_width(text, f_ascii, f_cjk)
    return total


def draw_spans(draw, x, y, spans, size):
    f_ascii = {w: mono(size, w) for w in ("regular", "medium", "semibold")}
    f_cjk = {400: han_sans(size, 400), 500: han_sans(size, 500), 600: han_sans(size, 600)}
    cx = x
    for text, fill, weight in spans:
        a_font = f_ascii[weight if weight in f_ascii else "regular"]
        c_font = f_cjk[600 if weight == "semibold" else (500 if weight == "medium" else 400)]
        for ch in text:
            f = c_font if is_cjk(ch) else a_font
            draw.text((cx, y), ch, font=f, fill=fill)
            cx += f.getlength(ch)
    return cx


def spans_text(spans):
    return "".join(t for t, _, _ in spans)


def rich_lines_for_query(raw_lines, width_chars_px, size=20):
    """Turn real query lines into wrapped rich lines, preserving every char."""
    out = []
    hit_re = re.compile(r"^(\s*)(\d+\. `)([^`]+)(`.*?)( · (?:cos|bm25) )(-?[\d.]+)$")
    for line in raw_lines:
        if line == "":
            out.append([])
            continue
        m = hit_re.match(line)
        if m:
            indent, pre, title, rest, score_sep, score = m.groups()
            spans = [
                (indent, TERM_DIM, "regular"),
                (pre + title + "`", TERM_FG, "semibold"),
                (rest, TERM_DIM, "regular"),
                (score_sep + score, TERM_SCORE, "medium"),
            ]
        elif line in ("BM25 only (trigram, passages)", "Vector only (768 dims)", "Fused (RRF)"):
            colour = TERM_ACCENT if line.startswith("Fused") else TERM_FG
            spans = [(line, colour, "semibold")]
        elif line.startswith("query:"):
            spans = [("query:", TERM_DIM, "medium"), (line[6:], TERM_FG, "medium")]
        elif line.startswith("duplicate document slots") or line.startswith("versions:"):
            spans = [(line, TERM_FAINT, "regular")]
        elif line.startswith("      "):
            spans = [(line, (167, 162, 147), "regular")]
        else:
            spans = [(line, (201, 196, 180), "regular")]

        # wrap on the plain text, then slice spans
        plain = spans_text(spans)
        compat = Image.new("RGBA", (10, 10))
        _ = compat
        wrapped = wrap_spans(spans, width_chars_px, size)
        out.extend(wrapped)
    return out


def wrap_spans(spans, max_width, size):
    f_ascii = mono(size, "regular")
    f_cjk = han_sans(size)
    plain = spans_text(spans)
    if plain == "":
        return [[]]
    if mixed_width(plain, f_ascii, f_cjk) <= max_width:
        return [spans]
    lead = len(plain) - len(plain.lstrip(" "))
    is_hit = plain.lstrip().startswith(tuple(f"{n}. `" for n in range(1, 10)))
    cont = " " * (lead + (5 if is_hit else 2))
    pieces = wrap_mixed(plain, f_ascii, f_cjk, max_width, cont)
    result = []
    # slice the original spans for each wrapped slice
    cursor = 0
    for idx, (piece, is_cont) in enumerate(pieces):
        if is_cont:
            # continuation includes indent prefix we added; skip matching prefix
            content = piece[len(cont):]
            # find content from cursor
            pos = plain.find(content, cursor)
            if pos < 0:
                pos = cursor
            end = pos + len(content)
            sliced = slice_spans(spans, pos, end)
            result.append([(cont, TERM_DIM, "regular")] + sliced)
            cursor = end
        else:
            end = cursor + len(piece)
            result.append(slice_spans(spans, cursor, end))
            cursor = end
    return result


def slice_spans(spans, start, end):
    out = []
    pos = 0
    for text, fill, weight in spans:
        n = len(text)
        a, b = max(start, pos), min(end, pos + n)
        if a < b:
            out.append((text[a - pos:b - pos], fill, weight))
        pos += n
        if pos >= end:
            break
    return out


def rich_lines_for_show(raw_lines, width_px, size=23):
    meta_re = re.compile(r"^([a-z]+):(\s+)(.*)$")
    out = []
    for line in raw_lines:
        if line == "":
            out.append([])
            continue
        m = meta_re.match(line)
        if m:
            label, gap, value = m.groups()
            weight = "semibold" if label == "title" else "medium"
            spans = [
                (label + ":", TERM_ACCENT, weight),
                (gap, TERM_DIM, "regular"),
                (value, TERM_FG, weight),
            ]
        else:
            spans = [(line, (232, 227, 213), "regular")]
        plain = spans_text(spans)
        if mixed_width(plain, mono(size), han_sans(size)) <= width_px:
            out.append(spans)
        else:
            lead = len(plain) - len(plain.lstrip(" "))
            cont = " " * (lead + (0 if m else 2))
            pieces = wrap_mixed(plain, mono(size), han_sans(size), width_px, cont)
            cursor = 0
            for _piece, is_cont in pieces:
                if is_cont:
                    content = _piece[len(cont):]
                    pos = plain.find(content, cursor)
                    if pos < 0:
                        pos = cursor
                    end = pos + len(content)
                    out.append([(cont, TERM_DIM, "regular")] + slice_spans(spans, pos, end))
                    cursor = end
                else:
                    end = cursor + len(_piece)
                    out.append(slice_spans(spans, cursor, end))
                    cursor = end
    return out


def rich_lines_for_ops(raw_lines, width_px, size=19, mode="import"):
    """Style the real gc import / gc jobs run lines chosen for the montage."""
    out = []
    for line in raw_lines:
        if line == "":
            out.append([])
            continue
        if line in ("gc import", "gc jobs run"):
            spans = [(line, TERM_FG, "semibold")]
        elif line.startswith("embedding:"):
            spans = [("embedding:", TERM_ACCENT, "medium"), (line[10:], (201, 196, 180), "regular")]
        elif line.startswith("source "):
            spans = [(line, (201, 196, 180), "regular")]
        elif line.startswith("job "):
            m = re.match(r"^(job \d+ )([^:]+)(: .*)$", line)
            if m:
                spans = [
                    (m.group(1), TERM_DIM, "regular"),
                    (m.group(2), TERM_FG, "medium"),
                    (m.group(3), (201, 196, 180), "regular"),
                ]
            else:
                spans = [(line, (201, 196, 180), "regular")]
        elif re.match(r"^(notes scanned|notes new|notes changed|jobs queued|handled|queue):", line):
            key, _, rest = line.partition(":")
            spans = [(key + ":", TERM_DIM, "regular"), (rest, TERM_FG, "medium")]
        elif line.startswith("  "):
            spans = [(line, (201, 196, 180), "regular")]
        else:
            spans = [(line, (201, 196, 180), "regular")]
        plain = spans_text(spans)
        if mixed_width(plain, mono(size), han_sans(size)) <= width_px:
            out.append(spans)
        else:
            lead = len(plain) - len(plain.lstrip(" "))
            pieces = wrap_mixed(plain, mono(size), han_sans(size), width_px, " " * (lead + 4))
            cursor = 0
            for piece, is_cont in pieces:
                if is_cont:
                    content = piece[len(" " * (lead + 4)):]
                    pos = plain.find(content, cursor)
                    if pos < 0:
                        pos = cursor
                    end = pos + len(content)
                    out.append([(" " * (lead + 4), TERM_DIM, "regular")] + slice_spans(spans, pos, end))
                    cursor = end
                else:
                    end = cursor + len(piece)
                    out.append(slice_spans(spans, cursor, end))
                    cursor = end
    return out


import re  # noqa: E402  (used above)


# --------------------------------------------------------------------------
# terminal geometry & drawing

TERM_X, TERM_Y, TERM_W, TERM_H = 110, 260, 1700, 762
FONT_SIZE = 20
LINE_H = 28


def make_terminal_shell(bg, x, y, w, h, title):
    """Draw shadow, panel, header bar and border onto bg (RGB)."""
    out = bg.convert("RGBA")
    shadow = Image.new("RGBA", (W, H), (0, 0, 0, 0))
    ImageDraw.Draw(shadow).rounded_rectangle(
        [x + 2, y + 20, x + w + 2, y + h + 26], radius=18, fill=(40, 32, 18, 110)
    )
    shadow = shadow.filter(ImageFilter.GaussianBlur(30))
    out = Image.alpha_composite(out, shadow)
    panel = Image.new("RGBA", (W, H), (0, 0, 0, 0))
    d = ImageDraw.Draw(panel)
    x0, y0, x1, y1 = x, y, x + w - 1, y + h - 1
    d.rounded_rectangle([x0, y0, x1, y1], radius=10, fill=TERM_BG + (255,))
    # header bar: slightly lifted tone and a hairline
    d.rounded_rectangle([x0, y0, x1, y0 + HEADER_H], radius=10, fill=(29, 28, 21, 255))
    d.rectangle([x0, y0 + HEADER_H - 11, x1, y0 + HEADER_H - 1], fill=(29, 28, 21, 255))
    d.line([x0, y0 + HEADER_H - 1, x1, y0 + HEADER_H - 1], fill=TERM_RULE + (255,), width=1)
    # three square window marks, ink style
    for i, col in enumerate([(192, 52, 29), (120, 113, 96), (78, 74, 62)]):
        d.rectangle([x0 + 20 + i * 18, y0 + 20, x0 + 28 + i * 18, y0 + 28], fill=col + (255,))
    title_font = mono(14, "medium")
    tw = title_font.getlength(title)
    d.text((x + (w - tw) / 2, y + 15), title, font=title_font, fill=TERM_DIM + (255,))
    # right side: tiny loopback cue
    status_font = mono(13, "regular")
    status = "127.0.0.1"
    sw = status_font.getlength(status)
    d.text((x + w - sw - 24, y + 16), status, font=status_font, fill=TERM_FAINT + (255,))
    out = Image.alpha_composite(out, panel)
    border = Image.new("RGBA", (W, H), (0, 0, 0, 0))
    ImageDraw.Draw(border).rounded_rectangle(
        [x, y, x + w - 1, y + h - 1], radius=10, outline=(250, 248, 243, 26), width=1
    )
    out = Image.alpha_composite(out, border)
    return out.convert("RGB")


class TerminalView:
    """Renders a terminal's content at a local time."""

    def __init__(self, shell_img, x, y, w, h, command, out_lines, size=FONT_SIZE,
                 line_h=LINE_H, type_cmd=True):
        self.shell = shell_img
        self.x, self.y, self.w, self.h = x, y, w, h
        self.size = size
        self.line_h = line_h
        self.command = command
        self.type_cmd = type_cmd
        self.all_lines = [("cmd", command)] + [("out", spans) for spans in out_lines]
        self.out_count = len(out_lines)
        self.content_x = x + PAD_X
        self.content_y = y + HEADER_H + PAD_TOP
        self.content_w = w - 2 * PAD_X
        self.content_h = h - HEADER_H - PAD_TOP - PAD_BOTTOM
        self.n_visible = max(1, int(self.content_h // line_h))

    def render(self, frame, local, cmd_chars, reveal, scroll=0.0, highlight=None,
               highlight_alpha=0.0, cursor_on=True):
        img = frame.copy()
        content = Image.new("RGBA", (self.content_w, self.content_h), (0, 0, 0, 0))
        d = ImageDraw.Draw(content)

        # highlight band behind the chosen output lines (indices in all_lines)
        if highlight is not None and highlight_alpha > 0:
            start, end = highlight  # inclusive start, exclusive end
            first = max(0, start - scroll)
            last = min(len(self.all_lines), end - scroll)
            if last > first:
                y0 = first * self.line_h - 4
                y1 = last * self.line_h - 4
                a = int(highlight_alpha * 255)
                d.rectangle([-PAD_X + 10, y0, self.content_w + PAD_X - 10, y1],
                            fill=(240, 98, 63, int(a * 0.10)))
                d.rectangle([-PAD_X + 10, y0, -PAD_X + 14, y1],
                            fill=(240, 98, 63, a))

        # command line
        cmd_line_y = 0 - scroll * self.line_h
        prompt = "$ "
        f_prompt = mono(self.size, "semibold")
        f_cmd = mono(self.size, "medium")
        d.text((0, cmd_line_y), prompt, font=f_prompt, fill=TERM_ACCENT + (255,))
        px = f_prompt.getlength(prompt)
        shown = self.command[: max(0, int(cmd_chars))]
        draw_mixed(d, (px, cmd_line_y), shown, f_cmd, han_sans(self.size, 500), TERM_FG)
        cx = px + mixed_width(shown, f_cmd, han_sans(self.size, 500))
        if self.type_cmd and cmd_chars < len(self.command) - 0.001 and cursor_on:
            d.rectangle([cx + 2, cmd_line_y + 3, cx + 12, cmd_line_y + self.size + 4],
                        fill=TERM_ACCENT + (255,))
        elif self.type_cmd and cursor_on and cmd_chars >= len(self.command) - 0.001 and reveal < 0.5:
            # cursor waits on the next line right after Enter
            d.rectangle([0, cmd_line_y + self.line_h + 3, 10, cmd_line_y + self.line_h + self.size + 4],
                        fill=TERM_ACCENT + (200,))

        # output lines
        shown_lines = int(reveal)
        for idx in range(min(shown_lines, self.out_count)):
            line_index = idx + 1
            y = line_index * self.line_h - 4 - scroll * self.line_h
            if y < -self.line_h or y > self.content_h:
                continue
            spans = self.all_lines[line_index][1]
            x = 0
            if spans:
                # indentation is in the spans text; draw from x=0
                draw_spans(d, x, y, spans, self.size)

        img.paste(content, (self.content_x, self.content_y), content)
        # Soft fade where scrollback is cut by the panel edge.
        fade_h = 26
        if scroll > 0.5:
            mask = Image.new("L", (self.content_w, fade_h))
            md = ImageDraw.Draw(mask)
            for r in range(fade_h):
                md.line([0, r, self.content_w, r], fill=int(255 * (1 - r / fade_h)))
            img.paste(TERM_BG, (self.content_x, self.content_y), mask)
        visible_px = (len(self.all_lines) - scroll) * self.line_h
        if visible_px > self.content_h:
            mask = Image.new("L", (self.content_w, fade_h))
            md = ImageDraw.Draw(mask)
            for r in range(fade_h):
                md.line([0, r, self.content_w, r], fill=int(255 * (r / fade_h)))
            img.paste(TERM_BG, (self.content_x, self.content_y + self.content_h - fade_h), mask)
        return img


# --------------------------------------------------------------------------
# scenes

HEADER_Y = 58


def brand_header(img, eyebrow):
    d = ImageDraw.Draw(img)
    # seal
    sx, sy, ss = 110, HEADER_Y - 4, 40
    d.rounded_rectangle([sx, sy, sx + ss, sy + ss], radius=2, fill=ACCENT)
    seal_font = han_serif(26, 700)
    ch = "钩"
    bb = d.textbbox((0, 0), ch, font=seal_font)
    d.text((sx + (ss - (bb[2] - bb[0])) / 2 - bb[0], sy + (ss - (bb[3] - bb[1])) / 2 - bb[1]),
           ch, font=seal_font, fill=(255, 252, 246))
    # brand name
    name_font = han_serif(29, 650)
    d.text((sx + ss + 16, sy - 2), "钩沉", font=name_font, fill=INK)
    latin = sans(15, 600)
    draw_spaced(d, (sx + ss + 86, sy + 14), "GOUCHEN", latin, MUTED, 2.6)
    # eyebrow on the right
    ey_font = sans(17, 600)
    ey_font_cn = han_sans(17, 600)
    ey = eyebrow.upper()
    ew = mixed_spaced_width(ey, ey_font, ey_font_cn, 2.4)
    draw_mixed_spaced(d, (W - 110 - ew, HEADER_Y + 10), ey, ey_font, ey_font_cn, MUTED, 2.4)
    # small vermilion dash before the eyebrow
    d.rectangle([W - 110 - ew - 34, HEADER_Y + 20, W - 110 - ew - 14, HEADER_Y + 22], fill=ACCENT)
    # hairline rule
    d.line([110, 118, W - 110, 118], fill=RULE, width=1)
    return img


def caption_block(img, headline, sub, local, t0=0.12):
    """Draw headline + sub with a short staggered fade/slide."""
    layer = Image.new("RGBA", (W, H), (0, 0, 0, 0))
    d = ImageDraw.Draw(layer)
    a1 = ease((local - t0) / 0.55)
    a2 = ease((local - t0 - 0.16) / 0.55)
    hf = serif(62, 520, 32)
    hf_cn = han_serif(58, 600)
    y1 = 134 + (1 - a1) * 14
    draw_mixed_runs(d, (110, y1), headline, hf, hf_cn, INK + (int(255 * a1),))
    sf = sans(24, 400)
    sf_cn = han_sans(24, 400)
    y2 = 206 + (1 - a2) * 10
    draw_mixed_runs(d, (110, y2), sub, sf, sf_cn, MUTED + (int(255 * a2),))
    return Image.alpha_composite(img.convert("RGBA"), layer).convert("RGB")


class QueryScene:
    def __init__(self, title_eyebrow, headline, sub, command, out_lines, duration,
                 highlight_range, terminal_title, reveal_start, reveal_end,
                 scroll_hold_start=None, poster_time=None, line_h=LINE_H):
        self.eyebrow = title_eyebrow
        self.headline = headline
        self.sub = sub
        self.command = command
        self.out_lines = out_lines
        self.duration = duration
        self.highlight_range = highlight_range
        self.terminal_title = terminal_title
        self.reveal_start = reveal_start
        self.reveal_end = reveal_end
        self.scroll_hold_start = scroll_hold_start
        self.settle = None
        self.show_size = None
        self.line_h = line_h
        self.poster_time = poster_time
        self.shell = None
        self.bg = None
        self.view = None

    def prepare(self, paper):
        bg = paper.copy()
        bg = brand_header(bg, self.eyebrow)
        bg = caption_block(bg, self.headline, self.sub, 10.0)  # static caption baked
        self.shell = make_terminal_shell(bg, TERM_X, TERM_Y, TERM_W, TERM_H, self.terminal_title)
        self.view = TerminalView(self.shell, TERM_X, TERM_Y, TERM_W, TERM_H,
                                 self.command, self.out_lines, size=FONT_SIZE,
                                 line_h=self.line_h)

    def render(self, local):
        view = self.view
        n_cmd = len(self.command)
        type_dur = clamp(n_cmd * 0.032, 0.75, 1.9)
        cmd_chars = ease_out(clamp(local / type_dur, 0, 1)) * n_cmd
        enter_t = type_dur + 0.12
        # output streams in
        r_start = max(enter_t + 0.18, self.reveal_start)
        r_end = max(r_start + 0.6, self.reveal_end)
        reveal = 0.0 if local < r_start else clamp((local - r_start) / (r_end - r_start), 0, 1) * view.out_count
        if local >= r_end:
            reveal = view.out_count

        # scroll: while streaming follow the bottom; then settle on the fused block
        max_scroll = max(0, len(view.all_lines) - view.n_visible)
        total_shown = (1 if cmd_chars > 0 else 0) + int(reveal)
        follow = max(0, total_shown - view.n_visible + 0.6)
        follow = min(follow, max_scroll)
        settle_t = (self.scroll_hold_start if self.scroll_hold_start is not None else r_end + 0.15)
        target = follow
        if self.highlight_range is not None and local > settle_t:
            # Settle on a clean boundary: show Vector + Fused when they fit,
            # otherwise start just above the Fused header.
            texts = [spans_text(spans) if i > 0 else "" for i, (kind, spans) in enumerate(view.all_lines)]
            vec_idx = next((i for i, t in enumerate(texts) if t.startswith("Vector only")), None)
            fused_idx = next((i for i, t in enumerate(texts) if t.strip() == "Fused (RRF)"), None)
            if vec_idx is not None and vec_idx > 0 and len(view.all_lines) - (vec_idx - 1) <= view.n_visible:
                target = clamp(vec_idx - 1, 0, max_scroll)
            elif fused_idx is not None:
                target = clamp(fused_idx - 1, 0, max_scroll)
            else:
                first_line = self.highlight_range[0]
                target = clamp(first_line - 3, 0, max_scroll)
        anim = ease(clamp((local - settle_t) / 0.75, 0, 1)) if self.highlight_range else 1.0
        scroll = follow + (target - follow) * anim

        hl_alpha = 0.0
        if self.highlight_range is not None:
            hl_alpha = ease(clamp((local - (r_end + 0.05)) / 0.5, 0, 1))
        blink = (int(local * 2.2) % 2 == 0)
        return view.render(self.shell, local, cmd_chars, reveal, scroll=scroll,
                           highlight=self.highlight_range, highlight_alpha=hl_alpha,
                           cursor_on=blink)


class SplitScene:
    def __init__(self, eyebrow, headline, sub, left_cmd, left_lines, right_cmd, right_lines,
                 duration):
        self.eyebrow = eyebrow
        self.headline = headline
        self.sub = sub
        self.left_cmd = left_cmd
        self.left_lines = left_lines
        self.right_cmd = right_cmd
        self.right_lines = right_lines
        self.duration = duration
        self.left = None
        self.right = None
        self.bg = None

    def prepare(self, paper):
        bg = paper.copy()
        bg = brand_header(bg, self.eyebrow)
        bg = caption_block(bg, self.headline, self.sub, 10.0)
        gap = 24
        lw = 780
        rw = TERM_W - lw - gap
        top, h = 306, 588
        self.left_shell = make_terminal_shell(bg, 110, top, lw, h, "gc import — zsh")
        # right shell must be drawn on the base bg, not the left shell
        right_shell = make_terminal_shell(bg, 110 + lw + gap, top, rw, h, "gc jobs run — zsh")
        self.right_shell = right_shell
        self.left = TerminalView(self.left_shell, 110, top, lw, h, self.left_cmd,
                                 self.left_lines, size=18, line_h=27)
        self.right = TerminalView(right_shell, 110 + lw + gap, top, rw, h, self.right_cmd,
                                  self.right_lines, size=18, line_h=27)
        self.strip_bg = bg
        self.h = h
        self.top = top

    def render(self, local):
        # left pane
        lc = len(self.left_cmd)
        l_type = clamp(lc * 0.04, 0.5, 1.2)
        l_chars = ease_out(clamp((local - 0.35) / l_type, 0, 1)) * lc
        l_r0 = 0.35 + l_type + 0.2
        l_reveal = clamp((local - l_r0) / 1.5, 0, 1) * self.left.out_count
        left_img = self.left.render(self.left_shell, local, l_chars, l_reveal, scroll=0,
                                    cursor_on=False)
        # right pane
        rc = len(self.right_cmd)
        r_type = clamp(rc * 0.04, 0.5, 1.2)
        r_start = 1.15
        r_chars = ease_out(clamp((local - r_start) / r_type, 0, 1)) * rc
        r_r0 = r_start + r_type + 0.2
        r_reveal = clamp((local - r_r0) / 1.9, 0, 1) * self.right.out_count
        mask = rounded_mask(self.right.w, self.right.h, 10)
        right_frame = self.right.render(self.right_shell, local, r_chars, r_reveal, scroll=0,
                                        cursor_on=(int(local * 2.2) % 2 == 0))
        # composite right pane (clip to panel area)
        rx, ry = self.right.x, self.right.y
        left_img.paste(right_frame.crop((rx, ry, rx + self.right.w, ry + self.right.h)),
                       (rx, ry), mask)
        img = left_img
        # feature strip below terminals
        layer = Image.new("RGBA", (W, H), (0, 0, 0, 0))
        d = ImageDraw.Draw(layer)
        a = ease((local - 2.9) / 0.55)
        if a > 0:
            y = self.top + self.h + 34 + (1 - a) * 8
            items = [
                "ENGLISH + 中文",
                "LOCAL EMBEDDINGS",
                "ONE SQLITE FILE",
                "MACOS · MIT",
            ]
            x = 110
            f = sans(16, 600)
            f_cn = han_sans(16, 600)
            for i, item in enumerate(items):
                w = mixed_spaced_width(item, f, f_cn, 2.2)
                d.rectangle([x, y + 9, x + 9, y + 18], fill=ACCENT + (int(255 * a),))
                draw_mixed_spaced(d, (x + 20, y + 3), item, f, f_cn, INK + (int(235 * a),), 2.2)
                x += 20 + w + 46
        img = Image.alpha_composite(img.convert("RGBA"), layer).convert("RGB")
        return img


class IntroScene:
    def __init__(self, duration):
        self.duration = duration

    def prepare(self, paper):
        self.paper = paper
        # faint oversized seal-watermark characters on the right
        base = paper.convert("RGBA")
        wm = Image.new("RGBA", (W, H), (0, 0, 0, 0))
        d = ImageDraw.Draw(wm)
        f = han_serif(520, 600)
        d.text((1270, 330), "钩", font=f, fill=(232, 226, 213, 130))
        d.text((1390, 640), "沉", font=f, fill=(232, 226, 213, 95))
        self.wm = wm

    def render(self, local):
        img = self.paper.convert("RGBA")
        img = Image.alpha_composite(img, self.wm)
        layer = Image.new("RGBA", (W, H), (0, 0, 0, 0))
        d = ImageDraw.Draw(layer)

        # seal pop
        t = ease_out((local - 0.15) / 0.55)
        scale = 0.86 + 0.14 * t
        alpha = int(255 * t)
        ss = int(96 * scale)
        sx, sy = 140, 168
        seal_layer = Image.new("RGBA", (ss, ss), (0, 0, 0, 0))
        sd = ImageDraw.Draw(seal_layer)
        sd.rounded_rectangle([0, 0, ss - 1, ss - 1], radius=3, fill=ACCENT + (alpha,))
        sf = han_serif(int(62 * scale), 700)
        bb = sd.textbbox((0, 0), "钩", font=sf)
        sd.text(((ss - (bb[2] - bb[0])) / 2 - bb[0], (ss - (bb[3] - bb[1])) / 2 - bb[1]),
                "钩", font=sf, fill=(255, 252, 246, alpha))
        layer.alpha_composite(seal_layer, (sx, sy + 96 - ss))

        a_han = ease((local - 0.35) / 0.6)
        hf = han_serif(124, 650)
        d.text((264, 146 + (1 - a_han) * 16), "钩沉", font=hf, fill=INK + (int(255 * a_han),))
        a_lat = ease((local - 0.5) / 0.6)
        lf = sans(22, 600)
        draw_spaced(d, (270, 314 + (1 - a_lat) * 10), "GOUCHEN", lf, MUTED + (int(255 * a_lat),), 5.2)

        # headline, three serif lines
        lines = ["Search everything you saved,", "by the passage you", "half remember."]
        hfont = serif(88, 500, 40)
        y = 440
        for i, line in enumerate(lines):
            a = ease((local - 0.62 - i * 0.16) / 0.62)
            d.text((140, y + (1 - a) * 22), line, font=hfont, fill=INK + (int(255 * a),))
            y += 98

        # rule grows
        a_rule = ease((local - 1.2) / 0.6)
        if a_rule > 0:
            d.rectangle([140, 748, 140 + int(120 * a_rule), 751], fill=ACCENT + (255,))

        a_sub = ease((local - 1.35) / 0.6)
        sfont = sans(27, 400)
        d.text((140, 774 + (1 - a_sub) * 10),
               "Joplin notes · Vesper archive · RSS · folders · saved posts — one command, on your Mac.",
               font=sfont, fill=MUTED + (int(255 * a_sub),))
        a_tag = ease((local - 1.65) / 0.6)
        tfont = mono(19, "medium")
        d.text((140, 838 + (1 - a_tag) * 8),
               "$ gc query \"the passage I half remember\"",
               font=tfont, fill=(INK[0], INK[1], INK[2], int(190 * a_tag)))

        a_foot = ease((local - 2.0) / 0.6)
        ff = mono(15, "medium")
        draw_mixed_spaced(d, (140, 978), "LOCAL  ·  PRIVATE  ·  ENGLISH + 中文", ff,
                          han_sans(15, 500), FAINT + (int(255 * a_foot),), 2.2)
        img = Image.alpha_composite(img, layer)
        return img.convert("RGB")


class OutroScene:
    def __init__(self, duration):
        self.duration = duration

    def prepare(self, paper):
        self.paper = paper

    def render(self, local):
        img = self.paper.convert("RGBA")
        layer = Image.new("RGBA", (W, H), (0, 0, 0, 0))
        d = ImageDraw.Draw(layer)

        # centered seal
        t = ease_out((local - 0.1) / 0.5)
        a = int(255 * t)
        ss = 86
        sx = (W - ss) // 2
        sy = 176 + int((1 - t) * 10)
        d.rounded_rectangle([sx, sy, sx + ss, sy + ss], radius=3, fill=ACCENT + (a,))
        sf = han_serif(56, 700)
        bb = d.textbbox((0, 0), "钩", font=sf)
        d.text((sx + (ss - (bb[2] - bb[0])) / 2 - bb[0], sy + (ss - (bb[3] - bb[1])) / 2 - bb[1]),
               "钩", font=sf, fill=(255, 252, 246, a))

        a1 = ease((local - 0.35) / 0.6)
        nf = han_serif(60, 650)
        name = "钩沉"
        bb = d.textbbox((0, 0), name, font=nf)
        d.text(((W - (bb[2] - bb[0])) / 2 - bb[0], 296 + (1 - a1) * 12), name, font=nf,
               fill=INK + (int(255 * a1),))
        lf = sans(20, 600)
        lat = "G O U C H E N"
        lw = spaced_width(lat, lf, 3.0)
        draw_spaced(d, ((W - lw) / 2, 390), lat, lf, MUTED + (int(255 * a1),), 3.0)

        a2 = ease((local - 0.55) / 0.65)
        hf = serif(72, 500, 40)
        head = "Search the archive you already have."
        bb = d.textbbox((0, 0), head, font=hf)
        d.text(((W - (bb[2] - bb[0])) / 2 - bb[0], 500 + (1 - a2) * 16), head, font=hf,
               fill=INK + (int(255 * a2),))

        a3 = ease((local - 0.8) / 0.6)
        uf = mono(44, "semibold")
        url = "lsj5031.github.io/gouchen"
        bb = d.textbbox((0, 0), url, font=uf)
        uw = bb[2] - bb[0]
        ux, uy = (W - uw) / 2, 650 + (1 - a3) * 10
        d.text((ux, uy), url, font=uf, fill=ACCENT + (int(255 * a3),))
        # underline grows
        if a3 > 0:
            d.rectangle([ux, uy + 62, ux + int(uw * a3), uy + 65], fill=ACCENT + (int(180 * a3),))

        a4 = ease((local - 1.05) / 0.6)
        subf = sans(27, 400)
        subf_cn = han_sans(27, 400)
        sub = "One command. Local. English and 中文."
        sw = mixed_width(sub, subf, subf_cn)
        draw_mixed(d, ((W - sw) / 2, 760 + (1 - a4) * 8), sub, subf, subf_cn,
                   MUTED + (int(255 * a4),))

        a5 = ease((local - 1.3) / 0.6)
        if a5 > 0:
            pillf = sans(18, 600)
            labels = ["MACOS", "FREE & OPEN SOURCE", "MIT LICENCE", "GITHUB.COM/LSJ5031/GOUCHEN"]
            widths = [spaced_width(x, pillf, 2.0) + 34 for x in labels]
            gap = 14
            total = sum(widths) + gap * (len(labels) - 1)
            x = (W - total) / 2
            y = 842
            for label, w in zip(labels, widths):
                d.rounded_rectangle([x, y, x + w, y + 42], radius=21, outline=RULE + (int(255 * a5),), width=1)
                draw_spaced(d, (x + 17, y + 11), label, pillf, INK + (int(230 * a5),), 2.0)
                x += w + gap

        a6 = ease((local - 1.55) / 0.6)
        ff = mono(15, "medium")
        foot = "LOCAL ONLY  ·  NO CLOUD  ·  NO UPLOAD"
        fw = spaced_width(foot, ff, 2.4)
        draw_spaced(d, ((W - fw) / 2, 976), foot, ff, FAINT + (int(255 * a6),), 2.4)

        img = Image.alpha_composite(img, layer)
        return img.convert("RGB")


# --------------------------------------------------------------------------
# data -> lines


def pick_lines(lines, startswith_any):
    out = []
    for line in lines:
        for prefix in startswith_any:
            if line.startswith(prefix):
                out.append(line)
                break
    return out


def find_index(lines, prefix, start=0):
    for i in range(start, len(lines)):
        if spans_text(lines[i]).startswith(prefix):
            return i
    return None


def query_highlight_range(rich):
    """Line range (in all_lines, +1 for command line) of Fused hit 1 and its quote."""
    fused = None
    for i, spans in enumerate(rich):
        if spans_text(spans).strip() == "Fused (RRF)":
            fused = i
            break
    if fused is None:
        return None
    start = None
    end = fused + 1
    for i in range(fused + 1, len(rich)):
        text = spans_text(rich[i])
        if text.strip() == "" or text.startswith("duplicate") or text.startswith("versions"):
            break
        if start is None and text.lstrip().startswith("1. `"):
            start = i
        elif start is not None and re.match(r"^\s*\d+\. `", text):
            break
        if start is not None:
            end = i + 1
    if start is None:
        return None
    return (start + 1, end + 1)


def cmd_display(argv):
    parts = []
    for a in argv:
        if any(c in a for c in ' "()'):
            parts.append(f'"{a}"')
        else:
            parts.append(a)
    return " ".join(parts)


# --------------------------------------------------------------------------
# main


def build_scenes(capture):
    cmds = capture["commands"]
    # query scenes use every real line, wrapped to the terminal width
    char_w = mono(FONT_SIZE).getlength("M")
    wrap_w = TERM_W - 2 * PAD_X - 6
    en_raw = cmds["query_en"]["lines"]
    zh_raw = cmds["query_zh"]["lines"]
    en_rich = rich_lines_for_query(en_raw, wrap_w, FONT_SIZE)
    zh_rich = rich_lines_for_query(zh_raw, wrap_w, FONT_SIZE)

    show_raw = cmds["show"]["lines"]
    show_size = 26
    show_rich = rich_lines_for_show(show_raw, TERM_W - 2 * PAD_X - 6, show_size)

    # montage lines: exact captured lines, chosen from the real output
    imp = cmds["import"]["lines"]
    imp_pick = pick_lines(imp, [
        "gc import", "embedding: deferred", "source `joplin`",
        "notes scanned:", "notes new:", "notes changed:", "notes unchanged:",
        "notes deleted:", "jobs queued:", "files read:",
    ])
    jobs = cmds["jobs"]["lines"]
    jobs_pick = pick_lines(jobs, [
        "gc jobs run", "embedding:", "job 1 ", "job 2 ", "job 3 ",
        "job 12 ", "handled:", "queue:",
    ])
    left_rich = rich_lines_for_ops(imp_pick, 780 - 2 * PAD_X - 6, size=18, mode="import")
    right_rich = rich_lines_for_ops(jobs_pick, TERM_W - 780 - 24 - 2 * PAD_X - 6, size=18, mode="jobs")

    scenes = []
    scenes.append(IntroScene(4.4))
    scenes.append(QueryScene(
        "01 · ask in english",
        "Describe the passage you half remember.",
        "The real command, the real output: the right note, with its title, source and date.",
        cmd_display(cmds["query_en"]["argv"]), en_rich,
        9.2, None, "gc query — zsh",
        2.3, 4.2, poster_time=6.3,
    ))
    scenes.append(QueryScene(
        "02 · ask in 中文",
        "Ask in English or 中文.",
        "Same command, same index. Every hit keeps its provenance, and the vector hit works across languages.",
        cmd_display(cmds["query_zh"]["argv"]), zh_rich,
        8.4, None, "gc query — zsh",
        2.2, 4.0, poster_time=5.4, line_h=32,
    ))
    scenes.append(QueryScene(
        "03 · read the original",
        "Open the hit whole.",
        "Title, source, path and date — then the note itself. Never a paraphrase, never a summary.",
        "gc show joplin:n01", show_rich,
        6.6, None, "gc show — zsh",
        1.25, 3.0, poster_time=4.6,
    ))
    # make show terminal use the slightly larger font
    scenes[-1].show_size = show_size
    scenes.append(SplitScene(
        "04 · your archive, local",
        "One index for everything you saved.",
        "Joplin exports, Vesper backups, folders, RSS feeds and saved posts — read into one file on your Mac.",
        "gc import", left_rich, "gc jobs run --model gemma", right_rich, 5.6,
    ))
    scenes.append(OutroScene(4.8))

    # highlight ranges for the two query scenes
    en_hl = query_highlight_range(en_rich)
    zh_hl = query_highlight_range(zh_rich)
    scenes[1].highlight_range = en_hl
    scenes[2].highlight_range = zh_hl
    scenes[1].settle = 4.5
    scenes[2].settle = 4.3

    # timeline
    starts = []
    t = 0.0
    for i, sc in enumerate(scenes):
        starts.append(t)
        t += sc.duration - (OVERLAP if i < len(scenes) - 1 else 0)
    total = t
    for i, sc in enumerate(scenes):
        sc.start = starts[i]
        sc.end = starts[i] + sc.duration
    return scenes, total


def prepare_scenes(scenes, paper):
    for sc in scenes:
        if isinstance(sc, QueryScene):
            sc.prepare(paper)
            # custom font size for show scene
            if getattr(sc, "show_size", None):
                sz = sc.show_size
                view = TerminalView(sc.shell, TERM_X, TERM_Y, TERM_W, TERM_H, sc.command,
                                    sc.out_lines, size=sz, line_h=38)
                sc.view = view
        else:
            sc.prepare(paper)


def render_scene(sc, t):
    local = t - sc.start
    if isinstance(sc, QueryScene):
        if sc.settle is not None:
            sc.scroll_hold_start = sc.settle
        return sc.render(local)
    return sc.render(local)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--capture", default=os.path.join(HERE, "capture.json"))
    parser.add_argument("--out-dir", default=DEFAULT_OUT)
    parser.add_argument("--preview", action="store_true")
    parser.add_argument("--preview-dir", default="")
    parser.add_argument("--no-encode", action="store_true")
    args = parser.parse_args()

    with open(args.capture, encoding="utf-8") as fh:
        capture = json.load(fh)

    paper = make_paper()
    scenes, total = build_scenes(capture)
    prepare_scenes(scenes, paper)

    def frame_at(t):
        active = []
        for i, sc in enumerate(scenes):
            if t < sc.start or t >= sc.end:
                continue
            w = 1.0
            if i > 0 and t < sc.start + OVERLAP:
                w = (t - sc.start) / OVERLAP
            elif i < len(scenes) - 1 and t > sc.end - OVERLAP:
                w = (sc.end - t) / OVERLAP
            active.append((sc, clamp(w, 0, 1)))
        if not active:
            return paper
        if len(active) == 1:
            return render_scene(active[0][0], t)
        (sa, wa), (sb, wb) = active[0], active[1]
        a = render_scene(sa, t)
        b = render_scene(sb, t)
        mix = ease(wb / max(1e-6, wa + wb))
        return Image.blend(a, b, mix)

    if args.preview:
        out_dir = args.preview_dir or os.path.join(tempfile.gettempdir(), "gouchen-promo-preview")
        os.makedirs(out_dir, exist_ok=True)
        picks = []
        for sc in scenes:
            if isinstance(sc, IntroScene):
                picks += [1.0, 3.2]
            elif isinstance(sc, OutroScene):
                picks += [sc.start + 2.6]
            elif isinstance(sc, QueryScene):
                picks += [sc.start + 1.0, sc.start + sc.duration - 0.8]
            else:
                picks += [sc.start + sc.duration - 0.7]
        for i, t in enumerate(picks):
            frame_at(t).save(os.path.join(out_dir, f"preview-{i:02d}-{t:05.2f}.png"))
        # contact sheet
        cols = 4
        rows = math.ceil(len(picks) / cols)
        sheet = Image.new("RGB", (cols * 480, rows * 270), (0, 0, 0))
        for i, t in enumerate(picks):
            sheet.paste(frame_at(t).resize((480, 270), Image.LANCZOS),
                        ((i % cols) * 480, (i // cols) * 270))
        sheet_path = os.path.join(out_dir, "contact-sheet.jpg")
        sheet.save(sheet_path, quality=90)
        print(out_dir)
        print(sheet_path)
        print(f"total {total:.2f} s")
        return

    os.makedirs(args.out_dir, exist_ok=True)
    # poster: scene 1 at its settled, highlighted frame
    poster_t = scenes[1].start + (scenes[1].poster_time or 5.5)
    poster = frame_at(poster_t)
    poster_path = os.path.join(args.out_dir, "gouchen-promo-poster.png")
    poster.save(poster_path, optimize=True)
    print("poster", poster_path)

    if args.no_encode:
        return

    mp4 = os.path.join(args.out_dir, "gouchen-promo.mp4")
    webm = os.path.join(args.out_dir, "gouchen-promo.webm")
    total_frames = int(round(total * FPS))

    cmd = [
        "ffmpeg", "-y", "-v", "error",
        "-f", "rawvideo", "-pix_fmt", "rgb24", "-s", f"{W}x{H}", "-r", str(FPS), "-i", "-",
        "-c:v", "libx264", "-preset", "slow", "-crf", "18",
        "-pix_fmt", "yuv420p", "-profile:v", "high", "-level", "4.1",
        "-movflags", "+faststart", "-an", mp4,
    ]
    proc = subprocess.Popen(cmd, stdin=subprocess.PIPE)
    for i in range(total_frames):
        t = i / FPS
        proc.stdin.write(frame_at(t).tobytes())
        if i % 90 == 0:
            print(f"frame {i}/{total_frames}", flush=True)
    proc.stdin.close()
    if proc.wait() != 0:
        sys.exit("ffmpeg mp4 encode failed")
    print("mp4", mp4, os.path.getsize(mp4) // 1024, "KB")

    # VP9 fallback
    budget = 12 * 1024 * 1024
    for crf in (34, 38, 42, 46):
        subprocess.run([
            "ffmpeg", "-y", "-v", "error", "-i", mp4,
            "-c:v", "libvpx-vp9", "-b:v", "0", "-crf", str(crf),
            "-row-mt", "1", "-deadline", "good", "-cpu-used", "2",
            "-pix_fmt", "yuv420p", "-an", webm,
        ], check=True)
        size = os.path.getsize(webm)
        print(f"webm crf {crf}: {size // 1024} KB")
        if size <= budget:
            break
    print("webm", webm, os.path.getsize(webm) // 1024, "KB")
    print(f"duration {total:.2f} s")


if __name__ == "__main__":
    main()
