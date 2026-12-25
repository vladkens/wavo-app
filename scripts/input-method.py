#!/usr/bin/env python3
"""Wavo's input method bundle inside the app shipo made, then the app signed again over it.

  scripts/input-method.py <app> <wavo-input>

`<app>/Contents/Library/Input Methods/<Name> Input.app`: the binary `wavo-input` (its `main`
serves nimbo's input method) and the Info.plist it prints (`nimbo::input_method::info_plist`).
Its id and name follow the app's, so Wavo Dev's never clashes with Wavo's: `me.vladkens.wavo` has
`me.vladkens.inputmethod.wavo`, "Wavo Input". The input method answers only an app signed by its
own team, with the hardened runtime: it is signed by the identity that signed the app, then the
app again over it, its entitlements kept. shipo can't put a bundle inside the app yet, hence this
step after `shipo app`.
"""

import plistlib
import shutil
import subprocess
import sys
from pathlib import Path

EXE = "wavo-input"


def identity(app: Path) -> str:
    """Who signed the app, as `codesign --sign` takes it: `-` when ad hoc."""
    out = subprocess.run(["codesign", "-dvv", app], capture_output=True, text=True, check=True).stderr
    names = [ln.split("=", 1)[1] for ln in out.splitlines() if ln.startswith("Authority=")]
    return names[0] if names else "-"


def sign(path: Path, who: str, *extra: str) -> None:
    stamp = "--timestamp" if who.startswith("Developer ID") else "--timestamp=none"
    cmd = ["codesign", "--force", "--sign", who, "--options", "runtime", stamp, *extra, path]
    subprocess.run(cmd, check=True)


def main() -> None:
    if len(sys.argv) != 3:
        sys.exit(__doc__)

    app, exe = Path(sys.argv[1]), Path(sys.argv[2])
    info = plistlib.loads((app / "Contents/Info.plist").read_bytes())
    *org, last = info["CFBundleIdentifier"].split(".")
    im_id = ".".join([*org, "inputmethod", last])
    name = f"{info['CFBundleName']} Input"
    version = info["CFBundleShortVersionString"]
    plist = subprocess.run([exe, "info-plist", im_id, name, EXE, version], capture_output=True, text=True, check=True)

    who = identity(app)
    im = app / "Contents/Library/Input Methods" / f"{name}.app"
    shutil.rmtree(im.parent, ignore_errors=True)
    (im / "Contents/MacOS").mkdir(parents=True)
    (im / "Contents/Info.plist").write_text(plist.stdout)
    shutil.copy2(exe, im / "Contents/MacOS" / EXE)
    subprocess.run(["xattr", "-cr", app], check=True)
    sign(im, who)
    sign(app, who, "--preserve-metadata=entitlements,requirements")
    subprocess.run(["codesign", "--verify", "--strict", "--deep", app], check=True)
    print(f"input method: {im_id} in {im}, signed by {who}", file=sys.stderr)


if __name__ == "__main__":
    main()
