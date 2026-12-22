"""Minimal macOS arm64 import libraries for the locked NetBurrow client.

These are linker declarations, not framework implementations. All calls are
resolved by dyld against macOS. No framework, SDK binary or header is bundled.
Use normal Xcode linking on Mac. For cross builds keep the names in sync with
the FFI declarations of objc2, winit, egui, wgpu, webbrowser and our AppKit UI.
Unknown imports must fail the link (no dummy functions or dynamic_lookup).
"""
from pathlib import Path
import shutil

IMPORTS = {
    "objc": """
        objc_release objc_msgSend objc_alloc objc_autoreleasePoolPop
        objc_retainAutoreleasedReturnValue objc_retain objc_autoreleasePoolPush
        objc_disposeClassPair objc_getClass objc_allocateClassPair objc_registerClassPair
        class_addProtocol objc_msgSendSuper object_getClass sel_registerName class_addMethod
        sel_getName class_addIvar objc_getProtocol class_getInstanceVariable protocol_getName
        class_isMetaClass class_getName objc_destroyWeak ivar_getOffset objc_initWeak
        objc_loadWeakRetained class_respondsToSelector objc_autoreleaseReturnValue
        class_getInstanceMethod method_setImplementation method_getImplementation
    """,
    "Foundation": "NSKeyValueChangeNewKey NSKeyValueChangeOldKey",
    "AppKit": """
        NSApp NSDeviceRGBColorSpace NSPasteboardTypeString NSViewFrameDidChangeNotification
        NSFilenamesPboardType NSAppKitVersionNumber NSAppearanceNameAqua
    """,
    "CoreFoundation": """
        CFRelease CFRetain CFStringGetBytes CFStringGetLength CFStringGetCStringPtr
        CFErrorCopyDescription CFRunLoopWakeUp CFRunLoopGetMain CFRunLoopSourceSignal
        CFRunLoopAddSource kCFRunLoopCommonModes CFRunLoopSourceCreate CFRunLoopAddObserver
        CFRunLoopObserverCreate CFUUIDGetUUIDBytes CFURLCreateWithBytes
        CFURLGetFileSystemRepresentation CFArrayCreate kCFTypeArrayCallBacks kCFAllocatorDefault
        CFURLGetString CFRunLoopTimerInvalidate CFRunLoopPerformBlock kCFRunLoopDefaultMode
        CFRunLoopAddTimer CFRunLoopTimerCreate CFRunLoopTimerSetNextFireDate CFDataGetBytePtr
        CFAbsoluteTimeGetCurrent
    """,
    "CoreGraphics": """
        CGImageCreate CGColorSpaceCreateDeviceRGB CGDataProviderCreateWithData
        CGDisplayPixelsWide CGDisplayPixelsHigh CGMainDisplayID
        CGDisplayModeRelease CGAssociateMouseAndMouseCursorPosition CGDisplayModeRetain
        CGWarpMouseCursorPosition CGShieldingWindowLevel CGReleaseDisplayFadeReservation
        CGDisplayFade CGDisplaySetDisplayMode CGDisplayCapture CGAcquireDisplayFadeReservation
        CGDisplayBounds CGDisplayModeGetRefreshRate
        CGDisplayCopyDisplayMode CGDisplayModelNumber CGDisplayRelease
        CGRestorePermanentDisplayConfiguration CGGetActiveDisplayList
        CGSSetWindowBackgroundBlurRadius CGSMainConnectionID
    """,
    "CoreVideo": """
        CVDisplayLinkRelease CVDisplayLinkGetNominalOutputVideoRefreshPeriod
        CVDisplayLinkCreateWithCGDisplay
    """,
    "CoreText": "CTFontCopyAttribute kCTFontURLAttribute",
    "CoreServices": "LSOpenFromURLSpec LSCopyDefaultApplicationURLForURL UCKeyTranslate",
    "Carbon": """
        LMGetKbdType TISGetInputSourceProperty kTISPropertyUnicodeKeyLayoutData
        TISCopyCurrentKeyboardLayoutInputSource
    """,
    "Metal": "MTLCopyAllDevices",
    # Objective-C runtime class lookup still needs these images loaded.
    "UserNotifications": "",
    "ServiceManagement": "",
    "QuartzCore": "",
    # winit 的显示器 UUID 接口来自 ColorSync，由 ApplicationServices 导出。
    # 误绑到 CoreGraphics 可通过链接，但在第一次枚举显示器时被 dyld 中止。
    "ApplicationServices": "CGDisplayCreateUUIDFromDisplayID CGDisplayGetDisplayIDFromUUID",
    "iconv": "",
}


def prepare(root: Path, zig: Path):
    libs = root / "usr/lib"
    libs.mkdir(parents=True, exist_ok=True)
    darwin = zig / "lib/libc/darwin"
    shutil.copyfile(darwin / "SDKSettings.json", root / "SDKSettings.json")
    for name in ("System", "c", "m"):
        shutil.copyfile(darwin / "libSystem.tbd", libs / f"lib{name}.tbd")
    for name, symbols in IMPORTS.items():
        if name in ("iconv", "objc"):
            version = "A" if name == "objc" else "2"
            install = f"/usr/lib/lib{name}.{version}.dylib"
            out = libs / f"lib{name}.tbd"
        else:
            version = "C" if name in ("AppKit", "Foundation") else "A"
            framework = f"System/Library/Frameworks/{name}.framework"
            install = f"/{framework}/Versions/{version}/{name}"
            out = root / framework / f"{name}.tbd"
        out.parent.mkdir(parents=True, exist_ok=True)
        decl = ("--- !tapi-tbd\ntbd-version: 4\ntargets: [ arm64-macos ]\n"
                f"install-name: '{install}'\n")
        if symbols:
            names = ", ".join("_" + s for s in symbols.split())
            decl += f"exports:\n  - targets: [ arm64-macos ]\n    symbols: [ {names} ]\n"
        out.write_text(decl + "...\n", encoding="ascii")
