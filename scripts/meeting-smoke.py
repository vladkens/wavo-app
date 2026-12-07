#!/usr/bin/env python3
"""A call recorded by the app in a Linux, macOS or Windows VM, its tracks and transcript checked:
the meetings' level 1 smoke (docs/plans/20261204-meetings.md, Tests).

  scripts/meeting-smoke.py <vm> [--no-build] [--runs main,echo,device] [--out <dir>]

Linux and Windows: the working tree (what git lists, uncommitted files too) is built in the guest
with its own toolchain; a path a local `[patch]` in .cargo/config.toml points to is copied to the
same path there (Windows: to C:/src/<n>-<its folder's name>, the guest's config pointing there).
macOS: `make bundle` on the host, target/Wavo.app copied to the guest and allowed to record
the system's audio (`trivm os grant`, after every copy: macOS ties a grant to the build). The call
fixtures come from `make fixtures`, the model (gigaam-multilingual-v2: English and a time for each
word) from the host's Hugging Face cache into the guest's, the voice activity detector and the
diarizer taken out of it, so the first meeting downloads them. Each run starts the app on the guest's
desktop with a home of its own, `wavo-app meeting start`, then plays the call: "Me" into the
guest's microphone with `trivm mic` (macOS: `WAVO_FAKE_MIC`, as a tap of every app would hear
trivm's player too), "Them" into the default output with `pw-play` (`paplay`, `afplay`;
Windows: .NET's SoundPlayer, from one script on the guest's clock, as an exec takes seconds to
start there, and "Me" as it begins); `meeting stop`, and the transcript is waited for.

  main    each track holds its side's fixture whole, as long as the meeting, nothing dropped (in
          a macOS VM "Them" up to 2%: its Core Audio drops I/O cycles of the tap, which the app
          fills with silence); the turns in order; each side's WER; no words of "Them" in "Me";
          each of the two voices of "Them" under a label of its own, "Me" never numbered.
  echo    `module-loopback` from the sink's monitor into the microphone, so "Me" hears the call:
          "Them" in "Me" about the loopback's latency later; with the echo setting on no words of
          "Them" in "Me", with it off they are there (two meetings). Linux only: on macOS the
          microphone is a file.
  offline the guest without its default route as the meeting records, so the detector's download
          fails: no transcript after Stop, the log says why; the route back, the app quit and
          started again, the transcript then. Linux only.
  device  a new null sink made the default as "Me" speaks before the cut, so the app's 2 s check
          finds it before "Them" speaks again: a seam in "Them", whose second half, played into
          the new sink at the cut, comes from its monitor. macOS: BlackHole made the default
          output, which the tap follows by itself: no seam, the second half heard whole.
          Windows: VB-CABLE's input made the default output (Core Audio's IPolicyConfig, as no
          tool in the guest sets it): a seam, the second half from its loopback.
  noserver  the app finds no sound server (PipeWire's guest only: on PulseAudio the microphone
          goes through it too): "Them" is silence, "Me" is whole, the log says why.

A check that fails only by a known issue of GigaAM's in wavo (words made up at the end of a piece
that ends in digital silence; a turn left out of a dense piece) shows as KNOWN, which is no pass
either: the exit status is 1 with a FAIL or a KNOWN.

Each run's meeting folder is copied to --out (target/meeting-smoke/<vm>/<run>). Needs trivm
($TRIVM, else on the PATH) and a Linux guest with PipeWire's or PulseAudio's pactl and pw-play or
paplay, a C compiler, pkg-config, ALSA's headers and rustup, or a macOS guest with BlackHole
(`trivm mic <vm>` puts it there) and a host with shipo and clang, or a Windows guest with rustup,
Visual Studio's C++ build tools and LLVM in C:/tools (ring builds with clang there), and VB-CABLE
for the device run.
"""

from __future__ import annotations

import argparse
import array
import json
import os
import re
import shlex
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import tomllib
import wave
from pathlib import Path, PureWindowsPath

ROOT = Path(__file__).resolve().parent.parent
FIXTURES = ROOT / "target/fixtures"
TRIVM = os.environ.get("TRIVM", "trivm")
MODEL = "gigaam-multilingual-v2"
MODEL_REPO = "models--vladkens--gigaam-multilingual-v2-e2e-rnnt-gguf"
VAD = "gigaam-vad"
DIARIZER = "nemotron-diarization"
# The models the first meeting downloads.
MEETING_REPOS = ["models--vladkens--gigaam-vad-gguf", "models--mudler--Nemotron-3-Diarization-GGUF"]
HF_HUB = Path(os.environ.get("HF_HOME", Path.home() / ".cache/huggingface")) / "hub"
# In the guest, Linux's; main() sets macOS's or Windows'.
MAC = False
WIN = False
# Windows: LLVM's clang for ring, unpacked from its release.
LLVM = "C:/tools/clang+llvm-23.1.6-aarch64-pc-windows-msvc/bin"
# Windows' second output: VB-CABLE's stereo input, as Core Audio names it.
OTHER_WIN = "CABLE Input (VB-Audio Virtual Cable)"
HOME = "/home/user"
GUEST = f"{HOME}/wavo-smoke"
APP = f"{GUEST}/src/target/release/wavo-app"
SPEAKER = "trivm-speaker"
# The echo's way back: what trivm's speaker plays into trivm's microphone, this late.
MIC_IN = "trivm-mic-in"
LOOPBACK_MS = 60
# The envelope's step: 5 ms of 16 kHz.
STEP = 80
# How far the tracks may be from each other, and a side's WER at most.
ALIGN_MS = 50
MAX_WER = 0.10
# What a macOS VM may drop of "Them", as its Core Audio drops I/O cycles.
DROPS_MAC = 0.02


def trivm(*args: str, check: bool = True) -> subprocess.CompletedProcess:
    r = subprocess.run([TRIVM, *args], text=True, capture_output=True)
    if check and r.returncode:
        sys.exit(f"trivm {' '.join(args)}: {r.stdout}{r.stderr}")
    return r


def sh(vm: str, line: str, check: bool = True) -> str:
    """A shell line in the guest, its output: sh's, PowerShell's on Windows."""
    return trivm("exec", vm, line, check=check).stdout


def q(text: str | Path) -> str:
    """`text` quoted for PowerShell."""
    return "'" + str(text).replace("'", "''") + "'"


def fresh(vm: str, path: str) -> None:
    """An empty folder at `path` in the guest."""
    if WIN:
        sh(vm, f"Remove-Item -Recurse -Force {q(path)} -ErrorAction SilentlyContinue; "
               f"New-Item -ItemType Directory -Force {q(path)} | Out-Null")
    else:
        sh(vm, f"rm -rf {path} && mkdir -p {path}")


def log(text: str) -> None:
    print(f"[{time.strftime('%H:%M:%S')}] {text}", flush=True)


# MARK: Setup


def tree(root: Path) -> list[str]:
    """The files git has or would add under `root`."""
    cmd = ["git", "-C", root, "ls-files", "-z", "--cached", "--others", "--exclude-standard"]
    out = subprocess.run(cmd, check=True, capture_output=True).stdout.decode()
    return [f for f in out.split("\0") if f and (root / f).is_file()]


def ship(vm: str, root: Path, dest: str) -> None:
    """`root`'s files to `dest` in the guest, in place of what is there."""
    with tempfile.TemporaryDirectory() as tmp:
        tgz = Path(tmp) / "tree.tgz"
        with tarfile.open(tgz, "w:gz") as tar:
            for f in tree(root):
                tar.add(root / f, arcname=f)

        if WIN:
            sh(vm, f"New-Item -ItemType Directory -Force {q(dest)} | Out-Null; Get-ChildItem "
                   f"{q(dest)} -Exclude target | Remove-Item -Recurse -Force")
        else:
            sh(vm, f"sudo mkdir -p {dest} && sudo chown user: {dest} && find {dest} -mindepth 1 "
                   f"-maxdepth 1 ! -name target -exec rm -rf {{}} +")
        trivm("cp", str(tgz), f"{vm}:{dest}/tree.tgz")
        if WIN:
            sh(vm, f"tar -xzf {q(dest + '/tree.tgz')} -C {q(dest)}; "
                   f"Remove-Item {q(dest + '/tree.tgz')}")
        else:
            sh(vm, f"cd {dest} && tar xzf tree.tgz && rm tree.tgz")


def patches() -> list[Path]:
    """The local checkouts a `[patch]` in .cargo/config.toml builds against."""
    config = ROOT / ".cargo/config.toml"
    if not config.is_file():
        return []

    table = tomllib.loads(config.read_text()).get("patch", {})
    paths = [dep.get("path") for source in table.values() for dep in source.values()]
    return [Path(p) for p in paths if p]


def build(vm: str) -> None:
    if MAC:
        return build_mac(vm)
    if WIN:
        return build_win(vm)

    for path in patches():
        log(f"{path}: copied to the same path in the guest, for the local [patch]")
        ship(vm, path, str(path))

    log("the working tree to the guest")
    sh(vm, f"mkdir -p {GUEST}")
    ship(vm, ROOT, f"{GUEST}/src")
    log("building in the guest (cargo build --release --locked)")
    # A failed build stops the smoke, rather than run the last one.
    out = sh(vm, f"cd {GUEST}/src && PATH=$HOME/.cargo/bin:$PATH cargo build --release --locked "
                 "> build.log 2>&1; built=$?; tail -3 build.log; exit $built")
    log(out.strip().splitlines()[-1] if out.strip() else "built")


def build_win(vm: str) -> None:
    config = (ROOT / ".cargo/config.toml").read_text()
    for i, path in enumerate(patches()):
        dest = f"C:/src/{i}-{path.name}"
        log(f"{path}: copied to {dest} in the guest, for the local [patch]")
        ship(vm, path, dest)
        config = config.replace(f'"{path}"', f'"{dest}"')

    log("the working tree to the guest")
    ship(vm, ROOT, f"{GUEST}/src")
    with tempfile.TemporaryDirectory() as tmp:
        (Path(tmp) / "config.toml").write_text(config)
        trivm("cp", str(Path(tmp) / "config.toml"), f"{vm}:{GUEST}/src/.cargo/config.toml")
    log("building in the guest (cargo build --release --locked)")
    out = sh(vm, f"$env:PATH = {q(LLVM)} + ';' + $env:USERPROFILE + '\\.cargo\\bin;' + "
                 f"$env:PATH; Set-Location {q(GUEST + '/src')}; cargo build --release --locked "
                 "*> build.log; $built = $LASTEXITCODE; Get-Content build.log -Tail 3; exit $built")
    log(out.strip().splitlines()[-1] if out.strip() else "built")


# macOS's default output by a part of its name, as no command line tool in the guest sets it.
DEFAULT_OUTPUT_C = r"""
#include <CoreAudio/CoreAudio.h>
#include <stdio.h>
#include <string.h>

static AudioObjectPropertyAddress global(AudioObjectPropertySelector selector) {
  return (AudioObjectPropertyAddress){selector, kAudioObjectPropertyScopeGlobal,
                                      kAudioObjectPropertyElementMain};
}

int main(int argc, char **argv) {
  AudioObjectPropertyAddress all = global(kAudioHardwarePropertyDevices);
  AudioObjectID ids[64];
  UInt32 size = sizeof ids;
  if (argc != 2 || AudioObjectGetPropertyData(kAudioObjectSystemObject, &all, 0, NULL, &size, ids))
    return 2;
  for (UInt32 i = 0; i < size / sizeof *ids; i++) {
    AudioObjectPropertyAddress named = global(kAudioObjectPropertyName);
    CFStringRef name = NULL;
    UInt32 n = sizeof name;
    char text[256] = "";
    if (AudioObjectGetPropertyData(ids[i], &named, 0, NULL, &n, &name)) continue;
    CFStringGetCString(name, text, sizeof text, kCFStringEncodingUTF8);
    CFRelease(name);
    if (!strstr(text, argv[1])) continue;
    AudioObjectPropertyAddress output = global(kAudioHardwarePropertyDefaultOutputDevice);
    OSStatus status =
        AudioObjectSetPropertyData(kAudioObjectSystemObject, &output, 0, NULL, sizeof *ids, &ids[i]);
    printf("the default output: %s (%d)\n", text, (int)status);
    return status != 0;
  }
  fprintf(stderr, "no device named %s\n", argv[1]);
  return 1;
}
"""

# Windows' default output: its name with no argument; with one, the output whose name has it made
# the default for every role, through Core Audio's undocumented IPolicyConfig, as the sound
# settings do it and no command in the guest does.
DEFAULT_OUTPUT_PS1 = r'''
param([string]$Name)
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;

[ComImport, Guid("A95664D2-9614-4F35-A746-DE8DB63617E6"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IMMDeviceEnumerator {
  int EnumAudioEndpoints(int dataFlow, int stateMask, out IMMDeviceCollection devices);
  int GetDefaultAudioEndpoint(int dataFlow, int role, out IMMDevice device);
}
[ComImport, Guid("0BD7A1BE-7A1A-44DB-8397-CC5392387B5E"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IMMDeviceCollection {
  int GetCount(out int count);
  int Item(int index, out IMMDevice device);
}
[ComImport, Guid("D666063F-1587-4E43-81F1-B948E807363F"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IMMDevice {
  int Activate(ref Guid iid, int clsCtx, IntPtr activationParams, [MarshalAs(UnmanagedType.IUnknown)] out object iface);
  int OpenPropertyStore(int access, out IPropertyStore store);
  int GetId([MarshalAs(UnmanagedType.LPWStr)] out string id);
}
[ComImport, Guid("886D8EEB-8CF2-4446-8D02-CDBA1DBDCF99"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IPropertyStore {
  int GetCount(out int count);
  int GetAt(int index, out PropertyKey key);
  int GetValue(ref PropertyKey key, out PropVariant value);
}
[StructLayout(LayoutKind.Sequential)]
struct PropertyKey { public Guid fmtid; public int pid; }
[StructLayout(LayoutKind.Explicit)]
struct PropVariant { [FieldOffset(0)] public short vt; [FieldOffset(8)] public IntPtr pointer; }
[ComImport, Guid("F8679F50-850A-41CF-9C72-430F290290C8"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IPolicyConfig {
  int GetMixFormat(); int GetDeviceFormat(); int ResetDeviceFormat(); int SetDeviceFormat();
  int GetProcessingPeriod(); int SetProcessingPeriod(); int GetShareMode(); int SetShareMode();
  int GetPropertyValue(); int SetPropertyValue();
  int SetDefaultEndpoint([MarshalAs(UnmanagedType.LPWStr)] string id, int role);
}
public static class DefaultOutput {
  static IMMDeviceEnumerator Enumerator() {
    return (IMMDeviceEnumerator)Activator.CreateInstance(Type.GetTypeFromCLSID(new Guid("BCDE0395-E52F-467C-8E3D-C4579291692E")));
  }
  static string Name(IMMDevice d) {
    IPropertyStore store; d.OpenPropertyStore(0, out store);
    var key = new PropertyKey { fmtid = new Guid("A45C254E-DF1C-4EFD-8020-67D146A850E0"), pid = 14 };
    PropVariant v; store.GetValue(ref key, out v);
    return Marshal.PtrToStringUni(v.pointer);
  }
  public static string Get() {
    IMMDevice d; Enumerator().GetDefaultAudioEndpoint(0, 0, out d);
    return Name(d);
  }
  public static string Set(string part) {
    IMMDeviceCollection all; Enumerator().EnumAudioEndpoints(0, 1, out all);
    int n; all.GetCount(out n);
    for (int i = 0; i < n; i++) {
      IMMDevice d; all.Item(i, out d);
      var name = Name(d);
      if (name.IndexOf(part, StringComparison.OrdinalIgnoreCase) < 0) continue;
      string id; d.GetId(out id);
      var policy = (IPolicyConfig)Activator.CreateInstance(Type.GetTypeFromCLSID(new Guid("870AF99C-171D-4F9E-AF0D-E63DF40C2BC9")));
      for (int role = 0; role < 3; role++) Marshal.ThrowExceptionForHR(policy.SetDefaultEndpoint(id, role));
      return name;
    }
    throw new Exception("no output named " + part);
  }
}
"@
if ($Name) { "the default output: " + [DefaultOutput]::Set($Name) } else { [DefaultOutput]::Get() }
'''


def build_mac(vm: str) -> None:
    log("building target/Wavo.app on the host (make bundle)")
    r = subprocess.run(["make", "-C", ROOT, "bundle"], capture_output=True, text=True)
    if r.returncode:
        sys.exit(f"make bundle: {r.stdout[-2000:]}{r.stderr[-2000:]}")

    with tempfile.TemporaryDirectory() as tmp:
        helper = Path(tmp) / "default-output"
        (Path(tmp) / "default-output.c").write_text(DEFAULT_OUTPUT_C)
        subprocess.run(["clang", "-O2", "-o", helper, Path(tmp) / "default-output.c",
                        "-framework", "CoreAudio", "-framework", "CoreFoundation"], check=True)
        tgz = Path(tmp) / "app.tgz"
        subprocess.run(["tar", "czf", tgz, "-C", ROOT / "target", "Wavo.app"], check=True)
        sh(vm, f"mkdir -p {GUEST} && rm -rf {GUEST}/Wavo.app")
        trivm("cp", str(tgz), f"{vm}:{GUEST}/app.tgz")
        trivm("cp", str(helper), f"{vm}:{GUEST}/default-output")
        sh(vm, f"cd {GUEST} && tar xzf app.tgz && rm app.tgz && chmod +x default-output")

    log("the app may record the system's audio (trivm os grant)")
    trivm("os", "grant", vm, f"{GUEST}/Wavo.app", "audio")


def model(vm: str) -> None:
    """The model in the guest's Hugging Face cache, as the host's has it."""
    repo = HF_HUB / MODEL_REPO
    files = sorted(repo.glob("snapshots/*/*.gguf"))
    if not files:
        sys.exit(f"{repo}: no {MODEL} in the host's Hugging Face cache")

    file = files[-1]
    rev = file.parent.name
    dest = f".cache/huggingface/hub/{MODEL_REPO}"
    size = file.stat().st_size
    there = f"{HOME}/{dest}/snapshots/{rev}/{file.name}"
    have = (f"(Get-Item {q(there)} -ErrorAction SilentlyContinue).Length" if WIN
            else f"wc -c < {there} 2>/dev/null")
    if sh(vm, have, False).strip() == str(size):
        return

    log(f"{MODEL} to the guest's Hugging Face cache")
    if WIN:
        sh(vm, f"New-Item -ItemType Directory -Force {q(f'{HOME}/{dest}/snapshots/{rev}')}, "
               f"{q(f'{HOME}/{dest}/refs')} | Out-Null; "
               f"Set-Content -NoNewline {q(f'{HOME}/{dest}/refs/main')} {q(rev)}")
    else:
        sh(vm, f"mkdir -p ~/{dest}/snapshots/{rev} ~/{dest}/refs && "
               f"echo -n {rev} > ~/{dest}/refs/main")
    trivm("cp", str(file.resolve()), f"{vm}:{HOME}/{dest}/snapshots/{rev}/{file.name}")


def no_detector(vm: str) -> None:
    """The voice activity detector and the diarizer out of the guest's Hugging Face cache."""
    for repo in MEETING_REPOS:
        there = f"{HOME}/.cache/huggingface/hub/{repo}"
        if WIN:
            sh(vm, f"if (Test-Path {q(there)}) {{ Remove-Item -Recurse -Force {q(there)} }}")
        else:
            sh(vm, f"rm -rf {there}")


def reaches(vm: str) -> bool:
    """Whether the guest reaches the Hugging Face hub: a real outage isn't the offline run's."""
    if WIN:
        line = ("(Invoke-WebRequest -Method Head -UseBasicParsing -TimeoutSec 10 "
                "https://huggingface.co).StatusCode")
    else:
        line = "curl -sI -m 10 -o /dev/null -w '%{http_code}' https://huggingface.co"
    return sh(vm, line, False).strip() == "200"


def fixtures(vm: str) -> dict:
    """The call's fixtures to the guest, and "Them" in two halves at the turn the device run
    switches at."""
    names = ["call-me.wav", "call-them.wav", "call.json", "call-me.txt", "call-them.txt"]
    missing = [n for n in names if not (FIXTURES / n).is_file()]
    if missing:
        sys.exit(f"{FIXTURES}: no {', '.join(missing)}: make fixtures")

    turns = json.loads((FIXTURES / "call.json").read_text())
    # Between the third turn and the fourth.
    cut_ms = (turns[2]["end_ms"] + turns[3]["start_ms"]) // 2
    pcm = read(FIXTURES / "call-them.wav")
    cut = cut_ms * 16
    fresh(vm, f"{GUEST}/fixtures")
    with tempfile.TemporaryDirectory() as tmp:
        for name, part in [("them-a.wav", pcm[:cut]), ("them-b.wav", pcm[cut:])]:
            write(Path(tmp) / name, part)
            trivm("cp", str(Path(tmp) / name), f"{vm}:{GUEST}/fixtures/{name}")

    for name in names:
        trivm("cp", str(FIXTURES / name), f"{vm}:{GUEST}/fixtures/{name}")

    return {"turns": turns, "cut_ms": cut_ms, "switch_ms": turns[2]["start_ms"]}


# MARK: A run


def play(vm: str, file: str) -> str:
    """The guest's line that plays `file` into the default output."""
    if MAC:
        return f"afplay {file}"
    return f"{'pw-play' if sh(vm, 'command -v pw-play', False).strip() else 'paplay'} {file}"


def cli(home: str, args: str) -> str:
    """The guest's line that runs the app's command line in `home`."""
    if WIN:
        # PowerShell doesn't wait for a GUI program such as this one, nor take its exit code.
        return (f"$env:WAVO_HOME = {q(home)}; $p = Start-Process -FilePath {q(APP)} -ArgumentList "
                f"{q(args)} -Wait -PassThru -NoNewWindow; exit $p.ExitCode")
    return f"WAVO_HOME={home} {APP} {args}"


def tail(vm: str, home: str, n: int) -> str:
    """The end of the app's logs in `home`."""
    if WIN:
        return sh(vm, f"Get-Content {q(home + '/wavo.log')} -Tail {n}", False)
    return sh(vm, f"tail -{n} {home}/*.log", False)


def start(vm: str, home: str, env: tuple[str, ...]) -> None:
    """The app on the guest's desktop with its home, "Me" from the fixture on macOS."""
    if MAC:
        mic = f"WAVO_FAKE_MIC={GUEST}/fixtures/call-me.wav"
        envs = " ".join(f"--env {shlex.quote(e)}" for e in (f"WAVO_HOME={home}", mic, *env))
        sh(vm, f"open -n {envs} --stdout {home}/stdout.log --stderr {home}/stderr.log "
               f"{GUEST}/Wavo.app")
        return

    if WIN:
        lines = ["@echo off", *(f'set "{e}"' for e in (f"WAVO_HOME={home}", *env)), f'"{APP}"']
        sh(vm, f"Set-Content -Encoding ascii {q(home + '/app.cmd')} "
               f"@({', '.join(q(line) for line in lines)})")
        sh(vm, f"desktop {home}/app.cmd")
        return

    sh(vm, f"printf '#!/bin/sh\\nexport WAVO_HOME=\"$1\"\\nshift\\n"
           f"exec env \"$@\" {APP}\\n' > {GUEST}/app.sh && chmod +x {GUEST}/app.sh")
    sh(vm, f"desktop {GUEST}/app.sh {home} {' '.join(env)}")


def schedule(vm: str, them: list[tuple[float, str]], during: list[tuple[float, str]]) -> dict:
    """"Me" into the microphone from the host, `them`'s files played in the guest and `during`'s
    lines run there at their seconds from now, each by an exec of its own; the guest times of
    what ran, in seconds."""
    times: dict[str, float] = {}

    # The guest's time in seconds; macOS's date has no %N.
    now = "date +%s.%N"
    if MAC:
        now = "perl -MTime::HiRes=time -e 'printf \"%.6f\\n\", time'"

    def guest(at: float, line: str, key: str) -> None:
        time.sleep(at)
        out = sh(vm, f"{now}; {line}")
        times[key] = float(out.split()[0])

    threads = [threading.Thread(target=guest, args=(at, play(vm, f"{GUEST}/fixtures/{f}"), f))
               for at, f in them]
    threads += [threading.Thread(target=guest, args=(at, line, line)) for at, line in during]
    for t in threads:
        t.start()

    if MAC:
        # The fake microphone plays it from the meeting's start.
        time.sleep(len(read(FIXTURES / "call-me.wav")) / 16000)
    else:
        trivm("mic", vm, str(FIXTURES / "call-me.wav"))
    for t in threads:
        t.join()
    return times


def schedule_win(vm: str, them: list[tuple[float, str]],
                 during: list[tuple[float, str]]) -> dict:
    """`schedule` on Windows, where an exec takes seconds to start: one script plays `them`'s
    files (loaded first) and runs `during`'s lines on the guest's own clock, and "Me" starts from
    the host as the script says it began."""
    items = sorted([(at, f, True) for at, f in them] + [(at, line, False) for at, line in during])
    last = max((i for i, it in enumerate(items) if it[2]), default=-1)
    now = "[DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()"
    lines = [f"$p{i} = New-Object Media.SoundPlayer {q(f'{GUEST}/fixtures/{what}')}; $p{i}.Load()"
             for i, (_, what, sound) in enumerate(items) if sound]
    lines.append(f"$t0 = {now}; \"go $t0\"")
    for i, (at, what, sound) in enumerate(items):
        lines.append(f"$wait = $t0 + {round(at * 1000)} - {now}; "
                     "if ($wait -gt 0) { Start-Sleep -Milliseconds $wait }")
        lines.append(f"\"{i} $({now})\"")
        if sound:
            # Play returns at once; a script that ends stops it.
            lines.append(f"$p{i}.{'PlaySync' if i == last else 'Play'}()")
        else:
            lines.append(f"{what}; if ($LASTEXITCODE) {{ throw 'exit ' + $LASTEXITCODE }}")

    times: dict[str, float] = {}
    p = subprocess.Popen([TRIVM, "exec", vm, "\n".join(lines)], stdout=subprocess.PIPE,
                         text=True)
    mic = threading.Thread(target=trivm, args=("mic", vm, str(FIXTURES / "call-me.wav")))
    for line in p.stdout:
        key, _, ms = line.strip().partition(" ")
        if key == "go":
            mic.start()
        elif key.isdigit() and ms.isdigit():
            times[items[int(key)][1]] = int(ms) / 1000
        elif line.strip():
            print(f"       {line.strip()}")
    if p.wait():
        sys.exit(f"the guest's schedule failed: {p.returncode}")
    mic.join()
    return times


def run(vm: str, name: str, settings: dict, them: list[tuple[float, str]],
        during: list[tuple[float, str]] = (), env: tuple[str, ...] = (),
        stopped=None) -> tuple[Path, dict]:
    """One meeting: the app started with `settings` in a home of its own (and `env`'s `K=V`), "Me"
    played into the microphone from the host, `them`'s files played in the guest at their seconds
    after the start, `during`'s shell lines run at theirs, `stopped(home, ls)` after Stop; the
    meeting's folder copied back, with the guest times of what played."""
    home = f"{GUEST}/runs/{name}"
    fresh(vm, home)
    if WIN:
        sh(vm, f"Set-Content -Encoding ascii {q(home + '/settings.json')} "
               f"{q(json.dumps(settings))}")
    else:
        sh(vm, f"echo {shlex.quote(json.dumps(settings))} > {home}/settings.json")
    start(vm, home, env)
    for _ in range(60):
        if trivm("exec", vm, cli(home, "meeting start"), check=False).returncode == 0:
            break
        time.sleep(1)
    else:
        sys.exit(f"{name}: the app didn't start: {tail(vm, home, 5)}")

    if WIN:
        times = schedule_win(vm, them, during)
    else:
        times = schedule(vm, them, during)

    time.sleep(1.0)
    sh(vm, cli(home, "meeting stop"))
    found = ""
    ls = (f"Get-ChildItem {q(home + '/meetings')} -Recurse -Filter transcript.md | "
          "ForEach-Object FullName" if WIN else f"ls {home}/meetings/*/transcript.md 2>/dev/null")
    if stopped:
        stopped(home, ls)
    for _ in range(180):
        found = sh(vm, ls, False).strip()
        if found:
            break
        time.sleep(1)
    else:
        sys.exit(f"{name}: no transcript: {tail(vm, home, 20)}")

    sh(vm, cli(home, "quit"), False)
    out = OUT / name
    RUNS.append(out)
    subprocess.run(["rm", "-rf", out], check=True)
    out.parent.mkdir(parents=True, exist_ok=True)
    folder = PureWindowsPath(found).parent.as_posix() if WIN else Path(found).parent
    trivm("cp", f"{vm}:{folder}", str(out))
    trivm("cp", f"{vm}:{home}/wavo.log", str(out / "wavo.log"), check=False)
    return out, times


# MARK: Checks


def read(path: Path) -> array.array:
    with wave.open(str(path)) as w:
        assert (w.getframerate(), w.getnchannels(), w.getsampwidth()) == (16000, 1, 2), path
        return array.array("h", w.readframes(w.getnframes()))


def write(path: Path, pcm: array.array) -> None:
    with wave.open(str(path), "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(16000)
        w.writeframes(pcm.tobytes())


def envelope(pcm: array.array) -> list[float]:
    return [sum(map(abs, pcm[i:i + STEP])) / STEP for i in range(0, len(pcm) - STEP + 1, STEP)]


def best(a: list[float], b: list[float], lags: range) -> tuple[int, float]:
    """The lag of `b` in `a` (in steps) where they match best, and their correlation there."""
    def corr(lag: int) -> float:
        pairs = [(a[i + lag], x) for i, x in enumerate(b) if 0 <= i + lag < len(a)]
        if len(pairs) < 2:
            return 0.0
        n = len(pairs)
        ma, mb = sum(p[0] for p in pairs) / n, sum(p[1] for p in pairs) / n
        cov = sum((p - ma) * (q - mb) for p, q in pairs)
        va = sum((p - ma) ** 2 for p, _ in pairs)
        vb = sum((q - mb) ** 2 for _, q in pairs)
        return cov / (va * vb) ** 0.5 if va and vb else 0.0

    return max(((lag, corr(lag)) for lag in lags), key=lambda x: x[1])


def words(text: str) -> list[str]:
    return re.findall(r"[\w']+", text.lower())


def wer(ref: str, hyp: str) -> float:
    r, h = words(ref), words(hyp)
    row = list(range(len(h) + 1))
    for i, rw in enumerate(r, 1):
        prev, row[0] = row[0], i
        for j, hw in enumerate(h, 1):
            prev, row[j] = row[j], min(row[j] + 1, row[j - 1] + 1, prev + (rw != hw))
    return row[-1] / max(len(r), 1)


def said(transcript: str) -> list[tuple[str, str]]:
    """The transcript's utterances: (side, text), "Them 1" and the others "them"."""
    found = re.findall(r"^\*\*(Me|Them)(?: \d+)?\*\* \[[\d:]+\] (?:\[[^\]]*\] )?(.*)$", transcript,
                       re.M)
    return [(side.lower(), text) for side, text in found]


def speakers(c: Checks, out: Path, turns: list[dict], at: int) -> None:
    """Each voice of "Them" under a label of its own, the label of the utterance that starts
    nearest each of its turns ("Them"'s fixture `at` ms into its track); "Me" never numbered."""
    text = (out / "transcript.md").read_text()
    lines = re.findall(r"^\*\*(Me|Them)( \d+)?\*\* \[(\d+):(\d+):(\d+)\]", text, re.M)
    c.check(not any(side == "Me" and n for side, n, *_ in lines), "\"Me\" never numbered")
    them = [((int(h) * 60 + int(m)) * 60_000 + int(s) * 1000, f"Them{n}")
            for side, n, h, m, s in lines if side == "Them"]
    labels: dict[str, set[str]] = {}
    for t in [t for t in turns if t["side"] == "them"]:
        nearest = min(them, key=lambda u: abs(u[0] - t["start_ms"] - at), default=(0, "none"))
        labels.setdefault(t["voice"], set()).add(nearest[1])

    one = [next(iter(v)) for v in labels.values() if len(v) == 1]
    c.check(len(one) == len(labels) == len(set(one)) and "Them" not in one,
            f"each voice of \"Them\" under a label of its own: {labels}")
    log_ = (out / "wavo.log").read_text(errors="replace") if (out / "wavo.log").is_file() else ""
    for line in re.findall(r"\d+ s of \"Them\" diarized in \S+", log_):
        print(f"       {line}")


class Checks:
    def __init__(self, name: str):
        self.name, self.failed, self.known = name, [], []

    def check(self, ok: bool, what: str) -> None:
        print(f"  {'ok  ' if ok else 'FAIL'} {what}", flush=True)
        if not ok:
            self.failed.append(f"{self.name}: {what}")

    def check_known(self, ok: bool, known: bool, what: str, issue: str) -> None:
        """A check that fails, where `known`, only by a known issue of wavo's: not a pass."""
        if ok or not known:
            return self.check(ok, what)

        print(f"  KNOWN {what}: {issue}", flush=True)
        self.known.append(f"{self.name}: {what}: {issue}")


def tracks(c: Checks, out: Path, manifest: dict) -> tuple[array.array, array.array]:
    me, them = read(out / "me.wav"), read(out / "them.wav")
    duration = manifest["duration_ms"]
    for side, pcm in [("me", me), ("them", them)]:
        info = manifest["tracks"][side]
        length = len(pcm) // 16
        c.check(abs(length - duration) <= 100,
                f"{side}.wav {length} ms long, the meeting {duration} ms")
        dropped = info.get("dropped_ms", 0)
        if MAC and side == "them":
            # The VM's Core Audio drops I/O cycles of the tap, more while the output starts: the
            # app puts silence in their place, so the rest keeps its time.
            c.check(dropped <= duration * DROPS_MAC, f"{side}: {dropped} ms dropped, the VM's "
                    f"I/O cycles (at most {DROPS_MAC:.0%})")
        else:
            c.check(dropped == 0, f"{side}: {dropped} ms dropped")
        print(f"       {side}: {info.get('device')}, {info.get('rate')} Hz, first sound at "
              f"{info.get('first_ms')} ms, drift {info.get('drift_ppm')} ppm")
    return me, them


def where(pcm: array.array, fixture: Path) -> tuple[int, float]:
    """Where `fixture` starts in the track, in ms, and how well it matches there."""
    track, fix = envelope(pcm), envelope(read(fixture))
    lag, corr = best(track, fix, range(0, max(1, len(track) - len(fix) + 200)))
    return lag * 5, corr


def located(c: Checks, side: str, pcm: array.array, fixture: Path, least: float) -> int:
    """Where `fixture` starts in the track, in ms, checked to be there whole."""
    at, corr = where(pcm, fixture)
    c.check(corr >= least, f"{side}: the fixture whole at {at} ms (correlation {corr:.2f})")
    return at


# Issues of GigaAM's in wavo, not of the capture, being fixed there: words made up at the end of a
# piece that ends in digital silence (a meeting's track does), and words left out of a piece though
# the track has them, which a single pass keeps: a whole turn of "Me" in a piece dense with speech,
# "Them"'s words, whose echo in "Me" then has nothing to match.
STRAY = "wavo: words made up after the speech, at the end of a piece that ends in silence"
DROPPED = "wavo: a turn left out of a dense piece, though it is in the track"
UNMATCHED = "wavo: words left out of \"Them\", so their echo in \"Me\" has nothing to match"


def known(out: Path, side: str, at: int, turns: list[dict]) -> tuple[list[str], list[dict]]:
    """`side`'s words over a second after its last turn, and its turns without a word though the
    track has them about as loud as the fixture, the fixture at `at` ms in the track."""
    lines = (out / f"{side}.words.jsonl").read_text().splitlines()
    heard = [w["start_ms"] - at for line in lines for w in json.loads(line)["words"]]
    texts = [w["text"] for line in lines for w in json.loads(line)["words"]]
    track, fixture = read(out / f"{side}.wav"), read(FIXTURES / f"call-{side}.wav")

    def loud(pcm: array.array, start_ms: int, end_ms: int) -> float:
        part = pcm[max(0, start_ms * 16):max(0, end_ms * 16)]
        return sum(map(abs, part)) / max(len(part), 1)

    mine = [t for t in turns if t["side"] == side]
    stray = [text for ms, text in zip(heard, texts) if ms > mine[-1]["end_ms"] + 1000]
    dropped = [t for t in mine
               if not any(t["start_ms"] - 300 <= ms <= t["end_ms"] for ms in heard)
               and loud(track, t["start_ms"] + at, t["end_ms"] + at)
               >= 0.5 * loud(fixture, t["start_ms"], t["end_ms"])]
    return stray, dropped


def unmatched(out: Path, only_them: set[str]) -> set[str]:
    """Words only "Them" says that "Me" heard where "Them"'s own words don't have them (within the
    echo's second and a half)."""
    def heard(side: str) -> list[tuple[int, str]]:
        lines = (out / f"{side}.words.jsonl").read_text().splitlines()
        return [(w["start_ms"], word) for line in lines for w in json.loads(line)["words"]
                for word in words(w["text"])]

    them = heard("them")
    return {word for ms, word in heard("me") if word in only_them
            and not any(x == word and abs(at - ms) <= 1500 for at, x in them)}


def without(ref_turns: list[dict], got: str, stray: list[str], dropped: list[dict]) -> tuple[str, str]:
    """The reference without the dropped turns and what was said without the stray words at its
    end."""
    ref = " ".join(t["text"] for t in ref_turns if t not in dropped)
    said_words = words(got)
    tail = [w.lower() for w in stray]
    if tail and words(" ".join(said_words[-len(tail):])) == words(" ".join(tail)):
        said_words = said_words[:-len(tail)]
    return ref, " ".join(said_words)


def transcript(c: Checks, out: Path, turns: list[dict], echo: bool | None,
               at: dict[str, int]) -> dict[str, float]:
    """The transcript's checks, each side's fixture `at` ms into its track; with the echo kept
    (`echo` False) "Me"'s own turns aren't told apart."""
    text = (out / "transcript.md").read_text()
    parts = said(text)
    result, issues, fixed = {}, {}, {}
    for side in ["me", "them"]:
        ref = (FIXTURES / f"call-{side}.txt").read_text()
        got = " ".join(t for s, t in parts if s == side)
        result[side] = wer(ref, got)
        stray, dropped = known(out, side, at[side], turns)
        if side == "me" and echo is False:
            stray, dropped = [], []
        mine = [t for t in turns if t["side"] == side]
        ref_fixed, got_fixed = without(mine, got, stray, dropped)
        # Only where the transcript ends with them: "Me"'s words hold the echo the transcript drops.
        if words(got_fixed) == words(got):
            stray = []
        issues[side], fixed[side] = (stray, dropped), wer(ref_fixed, got_fixed)
        for t in dropped:
            print(f"       {side}: no words for the turn at {t['start_ms'] + at[side]} ms: "
                  f"{t['text']!r}")
        if stray:
            print(f"       {side}: words after the last turn: {' '.join(stray)!r}")

    def collapse(sides: list[str]) -> list[str]:
        return [s for i, s in enumerate(sides) if i == 0 or sides[i - 1] != s]

    sides = collapse([s for s, _ in parts])
    dropped = [t for side in issues for t in issues[side][1]]
    # With the echo kept "Me" talks all along.
    if echo is not False:
        want = collapse([t["side"] for t in turns if t not in dropped])
        c.check_known(sides == collapse([t["side"] for t in turns]), sides == want,
                      f"the turns in order: {sides}", DROPPED)

    them_words = set(words((FIXTURES / "call-them.txt").read_text()))
    me_words = set(words((FIXTURES / "call-me.txt").read_text()))
    me_said = words(" ".join(t for s, t in parts if s == "me"))
    echoed = [w for w in me_said if w in them_words - me_words]
    print(f"       WER: Me {result['me']:.1%}, Them {result['them']:.1%}; words only "
          f"\"Them\" says in \"Me\": {len(echoed)} {echoed[:8]}")

    def issue(side: str, *more: str) -> str:
        stray, dropped = issues[side]
        found = [STRAY] * bool(stray) + [DROPPED] * bool(dropped)
        return "; ".join(found + list(more)) + f" ({fixed[side]:.1%} without them)" * bool(found)

    if echo is not False:
        # Echo the filter had no word of "Them" to match it with.
        left = set(echoed) <= unmatched(out, them_words - me_words) if echoed else False
        c.check_known(result["me"] <= MAX_WER and not echoed,
                      min(result["me"], fixed["me"]) <= MAX_WER and (not echoed or left)
                      and (any(issues["me"]) or left),
                      f"\"Me\" WER {result['me']:.1%}, no words of \"Them\" in it",
                      issue("me", *[UNMATCHED] * left))
    else:
        c.check(len(echoed) >= 10, f"the echo setting off: {len(echoed)} words of \"Them\" in "
                f"\"Me\" (WER {result['me']:.1%})")
    c.check_known(result["them"] <= MAX_WER, fixed["them"] <= MAX_WER and any(issues["them"]),
                  f"\"Them\" WER {result['them']:.1%}", issue("them"))
    return result


def starts(out: Path, turns: list[dict], offsets: dict[str, int]) -> None:
    """Each turn's first word against where the turn is in its track."""
    for side in ["me", "them"]:
        lines = (out / f"{side}.words.jsonl").read_text().splitlines()
        heard = [w for line in lines for w in json.loads(line)["words"]]
        for turn in [t for t in turns if t["side"] == side]:
            at = turn["start_ms"] + offsets[side]
            near = [w["start_ms"] for w in heard if abs(w["start_ms"] - at) < 1500]
            first = min(near, default=None)
            delta = "none" if first is None else f"{first - at:+d} ms"
            print(f"       {side} turn at {at} ms: first word {delta}")


# MARK: Runs


def main_run(vm: str, setup: dict, checks: list[Checks]) -> None:
    log("main: the call, \"Me\" into the microphone, \"Them\" into the default output")
    out, times = run(vm, "main", {"meetings_language": "en"}, [(0.0, "call-them.wav")])
    c = Checks("main")
    manifest = json.loads((out / "meeting.json").read_text())
    c.check(manifest["state"] == "done", f"the meeting {manifest['state']}")
    me, them = tracks(c, out, manifest)
    me_at = located(c, "me", me, FIXTURES / "call-me.wav", 0.8)
    them_at = located(c, "them", them, FIXTURES / "call-them.wav", 0.9)
    played = (times["call-them.wav"] * 1000 - manifest["started_at"])
    print(f"       \"Them\" played from {played:.0f} ms on the meeting's clock (the player's own "
          f"start included), in the track at {them_at} ms: {them_at - played:+.0f} ms")
    transcript(c, out, setup["turns"], None, {"me": me_at, "them": them_at})
    speakers(c, out, setup["turns"], them_at)
    starts(out, setup["turns"], {"me": me_at, "them": them_at})
    checks.append(c)


def echo_run(vm: str, setup: dict, checks: list[Checks]) -> None:
    if MAC or WIN:
        log("echo: skipped, Linux only (macOS' microphone is a file, Windows has no loopback "
            "module)")
        return

    module = sh(vm, f"pactl load-module module-loopback source={SPEAKER}.monitor sink={MIC_IN} "
                    f"latency_msec={LOOPBACK_MS}").strip()
    try:
        for on in [True, False]:
            name = f"echo-{'on' if on else 'off'}"
            log(f"{name}: \"Them\" also into the microphone {LOOPBACK_MS} ms later")
            settings = {"meetings_language": "en", "meetings_echo": on}
            out, _ = run(vm, name, settings, [(0.0, "call-them.wav")])
            c = Checks(name)
            manifest = json.loads((out / "meeting.json").read_text())
            me, them = tracks(c, out, manifest)
            if on:
                lag, corr = best(envelope(me), envelope(them), range(-200, 201))
                c.check(abs(lag * 5 - LOOPBACK_MS) <= ALIGN_MS and corr > 0.3,
                        f"\"Them\" in \"Me\" {lag * 5} ms later (the loopback's {LOOPBACK_MS} ms, "
                        f"correlation {corr:.2f})")
            at = {"me": where(me, FIXTURES / "call-me.wav")[0],
                  "them": where(them, FIXTURES / "call-them.wav")[0]}
            transcript(c, out, setup["turns"], on, at)
            checks.append(c)
            print(f"       {out / 'transcript.md'}")
    finally:
        sh(vm, f"pactl unload-module {module}", False)


def device_run(vm: str, setup: dict, checks: list[Checks]) -> None:
    cut, at = setup["cut_ms"] / 1000, setup["switch_ms"] / 1000
    log(f"device: a new default output at {at:.1f} s, the second half played into it at "
        f"{cut:.1f} s")
    halves = [(0.0, "them-a.wav"), (cut, "them-b.wav")]
    if MAC:
        try:
            out, times = run(vm, "device", {"meetings_language": "en"}, halves,
                             [(at, f"{GUEST}/default-output BlackHole")])
        finally:
            sh(vm, f"{GUEST}/default-output 'Apple Virtual'", False)
    elif WIN:
        helper = f"{GUEST}/default-output.ps1"
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "default-output.ps1").write_text(DEFAULT_OUTPUT_PS1)
            trivm("cp", str(Path(tmp) / "default-output.ps1"), f"{vm}:{helper}")
        output = f"powershell -NoProfile -ExecutionPolicy Bypass -File {q(helper)}"
        speakers = sh(vm, output).strip()
        try:
            out, times = run(vm, "device", {"meetings_language": "en"}, halves,
                             [(at, f"{output} {q(OTHER_WIN)}")])
        finally:
            sh(vm, f"{output} {q(speakers)}", False)
    else:
        module = sh(vm, "pactl load-module module-null-sink sink_name=smoke-other "
                        "sink_properties=device.description=Smoke-Other").strip()
        try:
            switch = f"pactl set-default-sink smoke-other"
            out, times = run(vm, "device", {"meetings_language": "en"}, halves, [(at, switch)])
        finally:
            sh(vm, f"pactl set-default-sink {SPEAKER}; pactl unload-module {module}", False)

    c = Checks("device")
    manifest = json.loads((out / "meeting.json").read_text())
    seams = [s for s in manifest["seams"] if s["track"] == "them"]
    if MAC:
        c.check(not seams, f"no seam in \"Them\", as the tap follows the output: {seams}")
    else:
        other = OTHER_WIN if WIN else "Smoke-Other"
        c.check(len(seams) == 1 and other in (seams[0].get("device") or ""),
                f"a seam in \"Them\": {seams}")
    me, them = tracks(c, out, manifest)
    b = located(c, "them's second half", them, Path(OUT / "them-b.wav"), 0.8)
    played = times["them-b.wav"] * 1000 - manifest["started_at"]
    c.check(abs(b - played) <= 300, f"the second half at {b} ms, played from {played:.0f} ms")
    at = {"me": where(me, FIXTURES / "call-me.wav")[0], "them": b - setup["cut_ms"]}
    transcript(c, out, setup["turns"], None, at)
    checks.append(c)


def noserver_run(vm: str, setup: dict, checks: list[Checks]) -> None:
    if MAC or WIN:
        log("noserver: skipped, Linux only")
        return

    if "PipeWire" not in sh(vm, "pactl info | grep '^Server Name'", False):
        log("noserver: skipped, as on PulseAudio the microphone goes through the server too")
        return

    log("noserver: the app finds no sound server (PULSE_SERVER to nowhere)")
    out, _ = run(vm, "noserver", {"meetings_language": "en"}, [],
                 env=("PULSE_SERVER=unix:/nonexistent",))
    c = Checks("noserver")
    manifest = json.loads((out / "meeting.json").read_text())
    me, them = tracks(c, out, manifest)
    c.check(not any(them), "them.wav is silence")
    said_log = (out / "wavo.log").read_text() if (out / "wavo.log").is_file() else ""
    c.check("no sound server" in said_log, "the log says there's no sound server")
    located(c, "me", me, FIXTURES / "call-me.wav", 0.8)
    parts = said((out / "transcript.md").read_text())
    got = " ".join(t for s, t in parts if s == "me")
    me_wer = wer((FIXTURES / "call-me.txt").read_text(), got)
    c.check(me_wer <= MAX_WER and all(s == "me" for s, _ in parts),
            f"only \"Me\" in the transcript, WER {me_wer:.1%}")
    checks.append(c)


def offline_run(vm: str, setup: dict, checks: list[Checks]) -> None:
    if MAC or WIN:
        log("offline: skipped, Linux only")
        return

    log(f"offline: no default route as the meeting records, no {VAD} nor {DIARIZER} in the cache")
    no_detector(vm)
    route = sh(vm, "ip route show default").strip()
    c = Checks("offline")
    c.check(reaches(vm), "the guest reaches huggingface.co with its route: no real outage")
    if c.failed:
        return checks.append(c)

    def back(home: str, ls: str) -> None:
        time.sleep(30)
        c.check(not sh(vm, ls, False).strip(), f"no transcript 30 s after Stop, without {VAD}")
        said_log = sh(vm, f"cat {home}/wavo.log", False)
        c.check(f"download {VAD}" in said_log, f"the log says {VAD}'s download failed")
        log("offline: the route back, the app quit and started again")
        sh(vm, f"sudo ip route replace {route}")
        c.check(reaches(vm), "the guest reaches huggingface.co with its route back")
        sh(vm, cli(home, "quit"), False)
        for _ in range(30):
            if not sh(vm, "pgrep -x wavo-app", False).strip():
                break
            time.sleep(1)
        start(vm, home, ())

    sh(vm, "sudo ip route del default")
    try:
        out, _ = run(vm, "offline", {"meetings_language": "en"}, [(0.0, "call-them.wav")],
                     stopped=back)
    finally:
        sh(vm, f"sudo ip route replace {route}", False)

    manifest = json.loads((out / "meeting.json").read_text())
    c.check(manifest["state"] == "done", f"the meeting {manifest['state']}")
    me, them = tracks(c, out, manifest)
    at = {"me": where(me, FIXTURES / "call-me.wav")[0],
          "them": where(them, FIXTURES / "call-them.wav")[0]}
    transcript(c, out, setup["turns"], None, at)
    checks.append(c)


def main() -> None:
    global OUT, MAC, WIN, HOME, GUEST, APP
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("vm")
    p.add_argument("--no-build", action="store_true", help="use the guest's last build")
    p.add_argument("--runs", default="main,echo,device")
    p.add_argument("--out", type=Path)
    a = p.parse_args()
    listed = [line.split() for line in trivm("list").stdout.splitlines()[1:]]
    system = next((row[1] for row in listed if row and row[0] == a.vm), "")
    if system.startswith("macos"):
        MAC, HOME = True, "/Users/user"
        GUEST = f"{HOME}/wavo-smoke"
        APP = f"{GUEST}/Wavo.app/Contents/MacOS/wavo-app"
    elif system.startswith("windows"):
        WIN, HOME = True, "C:/Users/user"
        GUEST = "C:/wavo-smoke"
        APP = f"{GUEST}/src/target/release/wavo-app.exe"
    OUT = a.out or ROOT / "target/meeting-smoke" / a.vm
    OUT.mkdir(parents=True, exist_ok=True)

    if not a.no_build:
        build(a.vm)
    model(a.vm)
    no_detector(a.vm)
    log(f"the guest {'reaches' if reaches(a.vm) else 'does not reach'} huggingface.co")
    setup = fixtures(a.vm)
    write(OUT / "them-b.wav", read(FIXTURES / "call-them.wav")[setup["cut_ms"] * 16:])
    checks: list[Checks] = []
    runs = {"main": main_run, "echo": echo_run, "device": device_run, "noserver": noserver_run,
            "offline": offline_run}
    for name in a.runs.split(","):
        runs[name](a.vm, setup, checks)

    if RUNS:
        c = Checks("detector")
        first = RUNS[0] / "wavo.log"
        said_log = first.read_text(errors="replace") if first.is_file() else ""
        for name in [VAD, DIARIZER]:
            c.check(f"model {name} downloaded" in said_log,
                    f"the first meeting downloaded {name} ({first})")
        checks.append(c)

    failed = [f for c in checks for f in c.failed]
    known_ = [f for c in checks for f in c.known]
    lines = [f"FAIL {f}" for f in failed] + [f"KNOWN {f}" for f in known_]
    print("\n" + ("\n".join(lines) if lines else "all checks passed"))
    sys.exit(1 if lines else 0)


OUT = Path()
RUNS: list[Path] = []

if __name__ == "__main__":
    main()
