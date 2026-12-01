/* Windows 7 / 8 / 8.1 compatibility shims for the legacy builds.
 *
 * SystemParametersInfoForDpi exists only on Windows 10 and later, but the
 * Slint winit backend calls it (through the windows crate) to read the
 * non-client metrics at a given DPI. The legacy build script removes the
 * function's import stub from the windows crate's import library, and this
 * object provides the symbol instead, on top of the classic
 * SystemParametersInfoW — which returns the same unscaled values the
 * caller asks for at 96 DPI, and the caller already tolerates failure.
 *
 * The __imp_ pointer is defined alongside the function because the
 * windows crate's generated bindings call through it.
 *
 * SystemParametersInfoW itself is resolved with GetProcAddress: this
 * object is linked after the import libraries, so a static reference to
 * its import pointer would not resolve.
 */
#include <windows.h>

typedef BOOL (WINAPI *SpiWFn)(UINT, UINT, PVOID, UINT);

static SpiWFn real_spi_w(void) {
    static SpiWFn fn = NULL;
    if (!fn) {
        HMODULE user32 = GetModuleHandleW(L"user32.dll");
        if (user32)
            fn = (SpiWFn)(void *)GetProcAddress(user32,
                                                "SystemParametersInfoW");
    }
    return fn;
}

BOOL WINAPI SystemParametersInfoForDpi(UINT uiAction, UINT uiParam,
                                       PVOID pvParam, UINT fWinIni,
                                       UINT dpi) {
    SpiWFn fn;
    (void)dpi;
    fn = real_spi_w();
    if (!fn)
        return FALSE;
    return fn(uiAction, uiParam, pvParam, fWinIni);
}

typedef BOOL (WINAPI *SpiForDpiFn)(UINT, UINT, PVOID, UINT, UINT);

#ifdef __i386__
/* 32-bit stdcall import pointers carry the argument-size suffix. */
SpiForDpiFn spi_for_dpi_imp __asm__("__imp__SystemParametersInfoForDpi@20") =
    SystemParametersInfoForDpi;
#else
SpiForDpiFn __imp_SystemParametersInfoForDpi = SystemParametersInfoForDpi;
#endif
