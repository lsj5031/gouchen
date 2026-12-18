#!/usr/bin/env python3
"""Run the real gouchen CLI on the demo notes and save its terminal output.

The demo index is built from scratch in a temporary HOME:

    gc import
    gc jobs run
    gc query "coffee that gets better after two weeks" --top 2
    gc query "一位乡村教师记了四十年的日记" --top 2
    gc show joplin:n01

`gc` prints bare lines to a terminal and adds a timestamp prefix when its
output is redirected to a pipe. This script strips that documented prefix so the
saved lines are exactly what a terminal shows. No line is edited or invented.

The embedding server (llama-server on 127.0.0.1:8080) must be running.

    python tools/promo/capture_promo.py \
        --gc ./target/release/gc --model gemma \
        --out tools/promo/capture.json
"""
import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from make_demo_notes import write_jex  # noqa: E402

PREFIX = re.compile(r"^\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2} (?:info|warn|error)  ")


def clean(text):
    lines = []
    for line in text.replace("\r\n", "\n").split("\n"):
        lines.append(PREFIX.sub("", line, count=1))
    while lines and lines[-1] == "":
        lines.pop()
    return lines


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--gc", default=os.path.join(HERE, "..", "..", "target", "release", "gc"))
    parser.add_argument("--model", default="gemma")
    parser.add_argument("--base-url", default="http://127.0.0.1:8080")
    parser.add_argument("--out", default=os.path.join(HERE, "capture.json"))
    parser.add_argument("--work", default="")
    args = parser.parse_args()

    gc_src = os.path.abspath(args.gc)
    if not os.path.exists(gc_src) and os.path.exists(gc_src + ".exe"):
        gc_src += ".exe"
    if not os.path.exists(gc_src):
        sys.exit(f"gc binary not found: {args.gc}")

    work = args.work or os.path.join(tempfile.gettempdir(), "gouchen-promo-capture")
    home = os.path.join(work, "home")
    corpus = os.path.join(home, ".local", "share", "corpus")
    bindir = os.path.join(work, "bin")
    shutil.rmtree(work, ignore_errors=True)
    os.makedirs(corpus)
    os.makedirs(bindir)

    jex = os.path.join(corpus, "notes.jex")
    write_jex(jex)
    with open(os.path.join(corpus, "sources.yaml"), "w", encoding="utf-8") as fh:
        fh.write(
            "corpus_dir: " + corpus.replace("\\", "/") + "\n"
            "sources:\n"
            "  - type: joplin-lite\n"
            "    name: joplin\n"
            "    path: " + jex.replace("\\", "/") + "\n"
            "fetch:\n"
            "  auto_queue: false\n"
        )

    target = os.path.join(bindir, "gc.exe" if os.name == "nt" else "gc")
    try:
        os.symlink(gc_src, target)
    except OSError:
        shutil.copy2(gc_src, target)
    if os.name == "nt":
        # The OCR runtime needs DirectML next to the binary, if it is there.
        dll_dir = os.path.dirname(gc_src)
        for name in ("DirectML.dll", "onnxruntime.dll"):
            candidate = os.path.join(dll_dir, name)
            if os.path.exists(candidate):
                shutil.copy2(candidate, os.path.join(bindir, name))

    env = dict(os.environ)
    env["HOME"] = home
    env["USERPROFILE"] = home
    env["PATH"] = bindir + os.pathsep + env.get("PATH", "")

    commands = [
        ("import", ["gc", "import"]),
        ("jobs", ["gc", "jobs", "run", "--model", args.model]),
        ("query_en", ["gc", "query", "coffee that gets better after two weeks",
                      "--top", "2", "--model", args.model]),
        ("query_zh", ["gc", "query", "一位乡村教师记了四十年的日记",
                      "--top", "2", "--model", args.model]),
        ("show", ["gc", "show", "joplin:n01"]),
    ]

    capture = {
        "model": args.model,
        "notes": 12,
        "commands": {},
    }
    for name, argv in commands:
        run_argv = [target] + argv[1:]
        proc = subprocess.run(run_argv, cwd=work, env=env, stdout=subprocess.PIPE,
                              stderr=subprocess.STDOUT, text=True, encoding="utf-8")
        if proc.returncode != 0:
            sys.stderr.write(proc.stdout)
            sys.exit(f"command failed ({proc.returncode}): {' '.join(argv)}")
        lines = clean(proc.stdout)
        capture["commands"][name] = {"argv": argv, "lines": lines}
        print(f"{name}: {len(lines)} lines")

    with open(args.out, "w", encoding="utf-8", newline="\n") as fh:
        json.dump(capture, fh, ensure_ascii=False, indent=2)
        fh.write("\n")
    print("wrote", args.out)


if __name__ == "__main__":
    main()
