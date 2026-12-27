#!/usr/bin/env python3
"""Verify packaged macOS RemoteOps Desktop .app bundle and native ABI libraries."""

from __future__ import annotations

import argparse
import ctypes
import json
import plistlib
import subprocess
import sys
import zipfile
from pathlib import Path


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--output-dir", required=True, help="Directory produced by Build-MacosDesktop.sh")
    parser.add_argument("--require-legal-files", action="store_true", help="Require full third-party notice files")
    args = parser.parse_args()

    out = Path(args.output_dir).resolve()
    app = out / "RemoteOps Desktop.app"
    if not app.is_dir():
        raise SystemExit(f"Missing app bundle: {app}")

    plist_path = app / "Contents" / "Info.plist"
    with plist_path.open("rb") as fh:
        plist = plistlib.load(fh)
    if plist.get("CFBundleExecutable") != "RemoteOps.Desktop":
        raise SystemExit(f"Unexpected CFBundleExecutable: {plist.get('CFBundleExecutable')!r}")
    if plist.get("CFBundleIdentifier") != "com.remoteops.desktop":
        raise SystemExit(f"Unexpected CFBundleIdentifier: {plist.get('CFBundleIdentifier')!r}")

    bin_dir = app / "Contents" / "MacOS"
    res_dir = app / "Contents" / "Resources"
    for rel in [
        bin_dir / "RemoteOps.Desktop",
        bin_dir / "libremoteops_human_controller.dylib",
        bin_dir / "libremoteops_view_decoder.dylib",
        res_dir / "RemoteOps.icns",
        res_dir / "LICENSE",
    ]:
        if not rel.is_file():
            raise SystemExit(f"Missing required bundle file: {rel}")

    if args.require_legal_files:
        for legal in ("LICENSE", "THIRD_PARTY_LICENSES.txt", "DEPENDENCIES.json"):
            if not (res_dir / legal).is_file():
                raise SystemExit(f"Missing required legal file in bundle Resources: {legal}")

    if sys.platform == "darwin":
        for dylib_name in ("libremoteops_human_controller.dylib", "libremoteops_view_decoder.dylib"):
            dylib_path = bin_dir / dylib_name
            otool_output = subprocess.check_output(["otool", "-D", str(dylib_path)], text=True)
            install_lines = [line.strip() for line in otool_output.splitlines() if line.strip()]
            expected_id = f"@rpath/{dylib_name}"
            if len(install_lines) < 2 or install_lines[1] != expected_id:
                raise SystemExit(
                    f"Unexpected Mach-O install name for {dylib_name}: {install_lines!r} (expected {expected_id!r})"
                )

    # Load VideoToolbox decoder dylib and verify C ABI lifecycle.
    decoder_lib = ctypes.CDLL(str(bin_dir / "libremoteops_view_decoder.dylib"))
    decoder_lib.ro_codec_new.argtypes = [ctypes.c_int] * 5
    decoder_lib.ro_codec_new.restype = ctypes.c_void_p
    decoder_lib.ro_codec_free.argtypes = [ctypes.c_void_p]
    decoder_lib.ro_codec_free.restype = None

    if decoder_lib.ro_codec_new(1, 1920, 1080, 30, 6_000_000):
        raise SystemExit("Viewer decoder unexpectedly accepted encode=1")
    dec = decoder_lib.ro_codec_new(0, 1920, 1080, 30, 6_000_000)
    if not dec:
        raise SystemExit("VideoToolbox ro_codec_new(0, ...) returned NULL")
    decoder_lib.ro_codec_free(dec)

    # Load Rust human-controller dylib and verify enrollment ABI round-trip.
    core_lib = ctypes.CDLL(str(bin_dir / "libremoteops_human_controller.dylib"))
    core_lib.ro_human_enroll.argtypes = [ctypes.c_char_p, ctypes.c_bool]
    core_lib.ro_human_enroll.restype = ctypes.c_void_p
    core_lib.ro_free_string.argtypes = [ctypes.c_void_p]
    core_lib.ro_free_string.restype = None

    ptr = core_lib.ro_human_enroll(b"invalid-code", False)
    if not ptr:
        raise SystemExit("ro_human_enroll returned NULL")
    try:
        payload = json.loads(ctypes.cast(ptr, ctypes.c_char_p).value.decode("utf-8"))
    finally:
        core_lib.ro_free_string(ptr)
    if "error" not in payload:
        raise SystemExit(f"Expected error field from invalid enrollment code, got: {payload}")

    zips = sorted(out.glob("RemoteOps-Desktop-macOS-*.zip"))
    if len(zips) != 1:
        raise SystemExit(f"Expected exactly 1 macOS desktop zip in {out}, found {zips}")
    with zipfile.ZipFile(zips[0], "r") as zf:
        names = zf.namelist()
        bad = [n for n in names if n.lower().endswith((".pdb", ".log", ".key", ".pem"))]
        if bad:
            raise SystemExit(f"Archive contains forbidden files: {bad[:10]}")

    print(f"macOS RemoteOps Desktop bundle smoke passed: {zips[0].name}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
