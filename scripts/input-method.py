#!/usr/bin/env python3
"""Wavo's input method bundle beside the app's binary, for shipo to put into the app and sign.

  scripts/input-method.py <wavo-input> <dir> [--id <app's id>] [--name <app's name>]

`<dir>/Contents/Library/Input Methods/<Name> Input.app`, shipo's `macos.contents`: the binary
`wavo-input` (its `main` serves nimbo's input method) and the Info.plist it prints
(`nimbo::input_method::info_plist`). Its id and name follow the app's, Cargo.toml's unless given,
so Wavo Dev's never clashes with Wavo's: `me.vladkens.wavo` has `me.vladkens.inputmethod.wavo`,
"Wavo Input".
"""

import argparse
import re
import shutil
import subprocess
import tomllib
from pathlib import Path

EXE = "wavo-input"


def main() -> None:
    pkg = tomllib.loads(Path("Cargo.toml").read_text())["package"]
    shipo = pkg["metadata"]["shipo"]
    args = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    args.add_argument("exe", type=Path)
    args.add_argument("dir", type=Path)
    args.add_argument("--id", default=shipo["id"])
    args.add_argument("--name", default=shipo["name"])
    args = args.parse_args()

    *org, last = args.id.split(".")
    im_id, name = ".".join([*org, "inputmethod", last]), f"{args.name} Input"
    version = re.match(r"\d+(\.\d+)*", pkg["version"])[0]
    cmd = [args.exe.resolve(), "info-plist", im_id, name, EXE, version]
    plist = subprocess.run(cmd, capture_output=True, text=True, check=True).stdout

    contents = args.dir / "Contents"
    shutil.rmtree(contents, ignore_errors=True)  # the other flavor's too
    im = contents / "Library/Input Methods" / f"{name}.app/Contents"
    (im / "MacOS").mkdir(parents=True)
    (im / "Info.plist").write_text(plist)
    shutil.copy2(args.exe, im / "MacOS" / EXE)


if __name__ == "__main__":
    main()
