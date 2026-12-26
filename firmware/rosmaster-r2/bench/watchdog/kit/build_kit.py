#!/usr/bin/env python3
"""Build the flash kit from this source, one exact image and one board's settings.

    python3 build_kit.py snapper_bench_watchdog.bin board.json KIT.zip

Copy board.example.json to board.json and fill it in. It holds names and fingerprints,
never the key itself. Keep it and the built kit out of the repository.
"""
import json
import pathlib
import sys
import zipfile

from layout import APP_LEN, WATCHDOG, require, sha

HERE = pathlib.Path(__file__).resolve().parent
BENCH = HERE.parents[1]
FILES = {name: HERE / name for name in
         ("__main__.py", "hardware.py", "layout.py", "stage.py", "update.py", "README.txt")}
FILES["watchdog_bench.py"] = BENCH / "watchdog/host/watchdog_bench.py"
FILES["drive_bench.py"] = BENCH / "drive/host/drive_bench.py"


def build(image, board, output):
    require(len(image) == APP_LEN and sha(image) == WATCHDOG, "This is not the image the kit is pinned to")
    wanted = json.loads((HERE / "board.example.json").read_text())
    require(board.keys() == wanted.keys() and all(type(v) is str for v in board.values()),
            f"board.json needs exactly these text fields: {', '.join(wanted)}")
    with zipfile.ZipFile(output, "x") as kit:  # never replaces a kit
        for name, path in FILES.items():
            kit.writestr(name, path.read_bytes())
        kit.writestr("watchdog.bin", image)
        kit.writestr("board.json", json.dumps(board, indent=2) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 4:
        sys.exit(__doc__)
    try:
        build(pathlib.Path(sys.argv[1]).read_bytes(), json.loads(pathlib.Path(sys.argv[2]).read_text()), sys.argv[3])
    except (OSError, ValueError) as error:
        sys.exit(f"STOP: {error}")
