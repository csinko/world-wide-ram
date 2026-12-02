#!/usr/bin/env python3
"""Pack Ring 2 HTML assets (esbuild JS/CSS minify + relative SVG path deltas + Zopfli/gzip)."""
import gzip
import os
import re
import shutil
import subprocess
import sys


def to_rel_svg(d: str) -> str:
    res = []
    for sub in d.split("Z"):
        pts = [(int(x), int(y)) for x, y in re.findall(r"(\d+),(\d+)", sub)]
        if not pts:
            continue
        x0, y0 = pts[0]
        seg = [f"M{x0} {y0}l"]
        px, py = x0, y0
        for x, y in pts[1:]:
            seg.append(f"{x - px} {y - py}")
            px, py = x, y
        res.append(" ".join(seg) + "z")
    return "".join(res).replace("l ", "l").replace(" -", "-")


def minify_html(src: str, rel_svg: bool = False) -> str:
    s = re.sub(r"<!--[\s\S]*?-->", "", src)
    if rel_svg:
        s = re.sub(
            r'(<path class="land" d=")([\s\S]*?)("/>)',
            lambda m: m.group(1) + to_rel_svg(m.group(2)) + m.group(3),
            s,
        )
    # Extract <style>, <script>, <pre> blocks before collapsing HTML whitespace
    # so string literals (like indented .orb presets) and preformatted text stay intact!
    saved: list[str] = []

    def stash(html_block: str) -> str:
        idx = len(saved)
        saved.append(html_block)
        return f"\x00BLK{idx}\x00"

    if shutil.which("esbuild"):
        s = re.sub(
            r"<style[^>]*>([\s\S]*?)</style>",
            lambda m: stash(
                "<style>"
                + subprocess.check_output(
                    ["esbuild", "--loader=css", "--minify"], input=m.group(1).encode()
                )
                .decode()
                .strip()
                + "</style>"
            ),
            s,
        )
        s = re.sub(
            r"<script([^>]*)>([\s\S]*?)</script>",
            lambda m: stash(
                f"<script{m.group(1)}>"
                + subprocess.check_output(
                    ["esbuild", "--loader=js", "--minify", "--target=es2022"],
                    input=m.group(2).encode(),
                )
                .decode()
                .strip()
                + "</script>"
            ),
            s,
        )
    else:
        s = re.sub(r"<(style|script)[^>]*>[\s\S]*?</\1>", lambda m: stash(m.group(0)), s)
    s = re.sub(r"<pre[^>]*>[\s\S]*?</pre>", lambda m: stash(m.group(0)), s)

    s = re.sub(r">\s+<", "><", s)
    s = re.sub(r"[ \t]{2,}", " ", s)

    for idx, block in enumerate(saved):
        s = s.replace(f"\x00BLK{idx}\x00", block)
    return s.strip()


def compress_best(path: str) -> tuple[bytes, str]:
    if shutil.which("node"):
        br = subprocess.check_output(
            [
                "node",
                "-e",
                "const fs=require('fs'),z=require('zlib');process.stdout.write(z.brotliCompressSync(fs.readFileSync(process.argv[1]),{params:{[z.constants.BROTLI_PARAM_QUALITY]:11,[z.constants.BROTLI_PARAM_MODE]:z.constants.BROTLI_MODE_TEXT}}))",
                path,
            ]
        )
        return br, ".br"
    if shutil.which("zopfli"):
        return subprocess.check_output(["zopfli", "--gzip", "--i50", "-c", path]), ".gz"
    return gzip.compress(open(path, "rb").read(), 9), ".gz"


def main() -> None:
    if len(sys.argv) != 2:
        sys.exit("usage: pack-web.py <out-dir>")
    out_dir = sys.argv[1]
    os.makedirs(out_dir, exist_ok=True)

    assets = [
        ("index.html", "mission-control/index.html", True, True),
        ("play.html", "mission-control/play.html", True, False),
        ("RFC-0001.txt", "docs/RFC-0001.txt", False, False),
        (
            "orbit.1.txt",
            "man/orbit.1.txt" if os.path.exists("man/orbit.1.txt") else "man/orbit.1",
            False,
            False,
        ),
    ]

    total_packed = 0
    total_stripes = 0
    for name, src_path, is_html, rel_svg in assets:
        out_raw = os.path.join(out_dir, name)
        if is_html:
            packed = minify_html(open(src_path, encoding="utf-8").read(), rel_svg=rel_svg)
            open(out_raw, "w", encoding="utf-8").write(packed)
        else:
            shutil.copyfile(src_path, out_raw)

        comp_bytes, ext = compress_best(out_raw)
        open(out_raw + ext, "wb").write(comp_bytes)
        stripes = (len(comp_bytes) + 2023) // 2024
        total_packed += len(comp_bytes)
        total_stripes += stripes
        print(
            f"  [pack] {name:<14} raw={os.path.getsize(out_raw):5d} B -> {ext[1:]}={len(comp_bytes):5d} B ({stripes} Ring 2 stripe(s))"
        )

    # Cross-verify the EXACT minified play.html that will orbit in Ring 2!
    if os.path.exists("mission-control/test-play.mjs"):
        subprocess.check_call(
            ["node", "mission-control/test-play.mjs", os.path.join(out_dir, "play.html")]
        )
    print(f"  [pack] TOTAL Ring 2: {total_packed} B packed across {total_stripes} RS stripes")


if __name__ == "__main__":
    main()
