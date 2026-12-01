#!/usr/bin/env python3
"""Windows 7 / 8 / 8.1 patch for the Slint winit backend (legacy builds).

i-slint-backend-winit calls SystemParametersInfoForDpi (Windows 10+)
through the windows crate to read the message-font height when a context
is bound. The windows crate links that function with raw-dylib, so the
import is synthesized by rustc itself and no import-library surgery can
remove it; on Windows 7 / 8 / 8.1 the loader then refuses to start the
program. This patch rewrites that one call site in the extracted registry
sources (inside the legacy builds' dedicated CARGO_HOME): the function is
resolved at runtime with GetProcAddress, and on systems without it the
code falls back to SystemParametersInfoW — present since Windows 2000 and
returning the same unscaled values the call asks for at 96 DPI. The
caller already tolerates failure, so behavior elsewhere is unchanged.

Usage: patch-slint-dpi.py --cargo-root <CARGO_HOME>
Idempotent: a source tree that is already patched is left untouched.
Exits non-zero if the expected call site is not found.
"""

import argparse
import glob
import os
import sys

USE_OLD = """            use windows::Win32::UI::HiDpi::SystemParametersInfoForDpi;
            use windows::Win32::UI::WindowsAndMessaging::{
                NONCLIENTMETRICSW, SPI_GETNONCLIENTMETRICS,
            };
"""

USE_NEW = """            use windows::Win32::UI::WindowsAndMessaging::{
                NONCLIENTMETRICSW, SPI_GETNONCLIENTMETRICS, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
                SystemParametersInfoW,
            };
"""

CALL_OLD = """            let ok = unsafe {
                SystemParametersInfoForDpi(
                    SPI_GETNONCLIENTMETRICS.0,
                    metrics.cbSize,
                    Some(&mut metrics as *mut _ as *mut core::ffi::c_void),
                    0,
                    96,
                )
            }
            .is_ok();
"""

CALL_NEW = """            let ok = unsafe {
                // SystemParametersInfoForDpi needs Windows 10; resolve it at
                // runtime and fall back to SystemParametersInfoW (present
                // since Windows 2000) so this also runs on Windows 7 / 8 /
                // 8.1, where the 96-DPI values it returns are the same ones
                // the ForDpi call asks for.
                type SpiForDpi = unsafe extern "system" fn(
                    u32,
                    u32,
                    *mut core::ffi::c_void,
                    u32,
                    u32,
                ) -> i32;
                unsafe extern "system" {
                    fn GetModuleHandleW(name: *const u16) -> isize;
                    fn GetProcAddress(module: isize, name: *const i8) -> *const core::ffi::c_void;
                }
                let user32: Vec<u16> = "user32.dll\\0".encode_utf16().collect();
                let proc = GetProcAddress(
                    GetModuleHandleW(user32.as_ptr()),
                    b"SystemParametersInfoForDpi\\0".as_ptr() as *const i8,
                );
                if !proc.is_null() {
                    let for_dpi: SpiForDpi = core::mem::transmute(proc);
                    for_dpi(
                        SPI_GETNONCLIENTMETRICS.0,
                        metrics.cbSize,
                        &mut metrics as *mut _ as *mut core::ffi::c_void,
                        0,
                        96,
                    ) != 0
                } else {
                    SystemParametersInfoW(
                        SPI_GETNONCLIENTMETRICS,
                        metrics.cbSize,
                        Some(&mut metrics as *mut _ as *mut core::ffi::c_void),
                        SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
                    )
                    .is_ok()
                }
            };
"""

MARKER = "SpiForDpi"


def patch_file(path):
    with open(path, encoding="utf-8") as fh:
        text = fh.read()
    if MARKER in text:
        print(f"   already patched: {path}")
        return True
    if text.count(USE_OLD) != 1 or text.count(CALL_OLD) != 1:
        print(f"   call site not found in {path}", file=sys.stderr)
        return False
    text = text.replace(USE_OLD, USE_NEW).replace(CALL_OLD, CALL_NEW)
    with open(path, "w", encoding="utf-8") as fh:
        fh.write(text)
    print(f"   patched the SystemParametersInfoForDpi call site: {path}")
    return True


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--cargo-root", required=True)
    args = parser.parse_args()
    pattern = os.path.join(
        args.cargo_root, "registry", "src", "*", "i-slint-backend-winit-*", "lib.rs"
    )
    files = glob.glob(pattern)
    if not files:
        print(f"   no i-slint-backend-winit sources under {args.cargo_root}",
              file=sys.stderr)
        return 1
    return 0 if all(patch_file(path) for path in files) else 1


if __name__ == "__main__":
    sys.exit(main())
