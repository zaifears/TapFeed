//! Native child view/window over the `#video` box that `libmpv` renders into (`wid`):
//! - Windows: Win32 child `HWND`
//! - macOS: AppKit `NSView` subclass (`TapFeedVideoView`, click-through `hitTest: -> nil`)
//! - Linux: X11 child `Window` via `libX11.so.6` (X11 & XWayland)

#[derive(Clone, Copy)]
pub struct WindowGeo {
    pub parent: isize,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub scale: f64,
}

/// Must run at process start before GTK initializes X11 on Linux; no-op elsewhere.
#[cfg(target_os = "linux")]
pub fn init_threads() {
    imp::init_threads();
}

pub fn create(geo: WindowGeo, x: i32, y: i32, w: i32, h: i32) -> Result<isize, String> {
    imp::create(geo, x, y, w, h)
}

pub fn place(wid: isize, geo: WindowGeo, x: i32, y: i32, w: i32, h: i32) {
    imp::place(wid, geo, x, y, w, h);
}

pub fn show(wid: isize, visible: bool) {
    imp::show(wid, visible);
}

// ===========================================================================
// Windows: Win32 child HWND (100% unchanged behavior)
// ===========================================================================
#[cfg(target_os = "windows")]
mod imp {
    use super::WindowGeo;
    use std::sync::OnceLock;
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::Graphics::Gdi::{GetStockObject, BLACK_BRUSH};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, LoadCursorW, RegisterClassW, SetWindowPos, ShowWindow,
        HWND_TOP, IDC_ARROW, SWP_NOACTIVATE, SW_HIDE, SW_SHOWNOACTIVATE, WNDCLASSW,
        WS_CHILD, WS_CLIPCHILDREN, WS_CLIPSIBLINGS,
    };

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    static CLASS: OnceLock<Vec<u16>> = OnceLock::new();

    fn class_name() -> *const u16 {
        CLASS
            .get_or_init(|| {
                let name = wide("TapFeedVideoHost");
                unsafe {
                    let wc = WNDCLASSW {
                        style: 0,
                        lpfnWndProc: Some(DefWindowProcW),
                        cbClsExtra: 0,
                        cbWndExtra: 0,
                        hInstance: GetModuleHandleW(std::ptr::null()),
                        hIcon: std::ptr::null_mut(),
                        hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
                        hbrBackground: GetStockObject(BLACK_BRUSH),
                        lpszMenuName: std::ptr::null(),
                        lpszClassName: name.as_ptr(),
                    };
                    RegisterClassW(&wc);
                }
                name
            })
            .as_ptr()
    }

    pub fn create(geo: WindowGeo, x: i32, y: i32, w: i32, h: i32) -> Result<isize, String> {
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class_name(),
                std::ptr::null(),
                WS_CHILD | WS_CLIPSIBLINGS | WS_CLIPCHILDREN,
                x,
                y,
                w.max(1),
                h.max(1),
                geo.parent as HWND,
                std::ptr::null_mut(),
                GetModuleHandleW(std::ptr::null()),
                std::ptr::null(),
            )
        };
        if hwnd.is_null() {
            return Err("CreateWindowExW failed for the video area".into());
        }
        place(hwnd as isize, geo, x, y, w, h);
        Ok(hwnd as isize)
    }

    pub fn place(hwnd: isize, _geo: WindowGeo, x: i32, y: i32, w: i32, h: i32) {
        unsafe {
            SetWindowPos(
                hwnd as HWND,
                HWND_TOP,
                x,
                y,
                w.max(1),
                h.max(1),
                SWP_NOACTIVATE,
            );
        }
    }

    pub fn show(hwnd: isize, visible: bool) {
        unsafe {
            ShowWindow(hwnd as HWND, if visible { SW_SHOWNOACTIVATE } else { SW_HIDE });
        }
    }
}

// ===========================================================================
// macOS: AppKit NSView subclass (Retina + flipped-Y aware, click-through)
// ===========================================================================
#[cfg(target_os = "macos")]
mod imp {
    use super::WindowGeo;
    use std::ffi::{c_char, c_void};
    use std::ptr::{null, null_mut};
    use std::sync::OnceLock;

    type Id = *mut c_void;
    type Sel = *const c_void;
    type Class = *mut c_void;

    #[cfg(target_arch = "aarch64")]
    type Bool = bool;
    #[cfg(not(target_arch = "aarch64"))]
    type Bool = i8;

    #[inline]
    fn to_bool(v: bool) -> Bool {
        #[cfg(target_arch = "aarch64")]
        {
            v
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            if v { 1 } else { 0 }
        }
    }

    #[inline]
    fn from_bool(v: Bool) -> bool {
        #[cfg(target_arch = "aarch64")]
        {
            v
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            v != 0
        }
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NSPoint {
        x: f64,
        y: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NSSize {
        width: f64,
        height: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NSRect {
        origin: NSPoint,
        size: NSSize,
    }

    #[link(name = "AppKit", kind = "framework")]
    #[link(name = "Foundation", kind = "framework")]
    #[link(name = "QuartzCore", kind = "framework")]
    #[link(name = "objc")]
    extern "C" {
        fn objc_getClass(name: *const c_char) -> Class;
        fn sel_registerName(name: *const c_char) -> Sel;
        fn objc_allocateClassPair(superclass: Class, name: *const c_char, extra: usize) -> Class;
        fn class_addMethod(cls: Class, name: Sel, imp: *const c_void, types: *const c_char) -> Bool;
        fn objc_registerClassPair(cls: Class);
        fn objc_msgSend();
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGColorGetConstantColor(name: *const c_void) -> *const c_void;
        static kCGColorBlack: *const c_void;
    }

    // Structs larger than 16 bytes come back through a hidden pointer on Intel Macs.
    #[cfg(target_arch = "x86_64")]
    extern "C" {
        fn objc_msgSend_stret();
    }

    unsafe extern "C" fn hit_test_nil(_self: Id, _cmd: Sel, _point: NSPoint) -> Id {
        null_mut()
    }

    fn video_view_class() -> Class {
        static CLS: OnceLock<usize> = OnceLock::new();
        *CLS.get_or_init(|| unsafe {
            let existing = objc_getClass(b"TapFeedVideoView\0".as_ptr() as *const c_char);
            if !existing.is_null() {
                return existing as usize;
            }
            let ns_view = objc_getClass(b"NSView\0".as_ptr() as *const c_char);
            let sub = objc_allocateClassPair(ns_view, b"TapFeedVideoView\0".as_ptr() as *const c_char, 0);
            if sub.is_null() {
                return ns_view as usize;
            }
            let sel = sel_registerName(b"hitTest:\0".as_ptr() as *const c_char);
            let _ = class_addMethod(
                sub,
                sel,
                hit_test_nil as *const c_void,
                b"@@:{CGPoint=dd}\0".as_ptr() as *const c_char,
            );
            objc_registerClassPair(sub);
            sub as usize
        }) as Class
    }

    unsafe fn is_flipped(parent: Id) -> bool {
        let f: unsafe extern "C" fn(Id, Sel) -> Bool = std::mem::transmute(objc_msgSend as *const ());
        from_bool(f(parent, sel_registerName(b"isFlipped\0".as_ptr() as *const c_char)))
    }

    /// Height of the parent view in points, read on the UI thread when the frame is applied
    /// (a value passed in from another thread could be stale after a resize).
    unsafe fn parent_height(parent: Id) -> f64 {
        let sel = sel_registerName(b"bounds\0".as_ptr() as *const c_char);
        #[cfg(target_arch = "x86_64")]
        {
            let mut out = std::mem::MaybeUninit::<NSRect>::uninit();
            let f: unsafe extern "C" fn(*mut NSRect, Id, Sel) = std::mem::transmute(objc_msgSend_stret as *const ());
            f(out.as_mut_ptr(), parent, sel);
            out.assume_init().size.height
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let f: unsafe extern "C" fn(Id, Sel) -> NSRect = std::mem::transmute(objc_msgSend as *const ());
            f(parent, sel).size.height
        }
    }

    unsafe fn to_ns_rect(geo: WindowGeo, x: i32, y: i32, w: i32, h: i32) -> NSRect {
        let scale = if geo.scale > 0.0 { geo.scale } else { 1.0 };
        let lx = f64::from(x) / scale;
        let ly_top = f64::from(y) / scale;
        let lw = (f64::from(w.max(1)) / scale).max(1.0);
        let lh = (f64::from(h.max(1)) / scale).max(1.0);

        let ly = if is_flipped(geo.parent as Id) {
            ly_top
        } else {
            (parent_height(geo.parent as Id) - ly_top - lh).max(0.0)
        };
        NSRect {
            origin: NSPoint { x: lx, y: ly },
            size: NSSize { width: lw, height: lh },
        }
    }

    pub fn create(geo: WindowGeo, x: i32, y: i32, w: i32, h: i32) -> Result<isize, String> {
        let parent = geo.parent as Id;
        if parent.is_null() {
            return Err("parent NSView is null".into());
        }
        unsafe {
            let cls = video_view_class();
            let alloc_fn: unsafe extern "C" fn(Class, Sel) -> Id =
                std::mem::transmute(objc_msgSend as *const ());
            let init_frame_fn: unsafe extern "C" fn(Id, Sel, NSRect) -> Id =
                std::mem::transmute(objc_msgSend as *const ());
            let set_bool_fn: unsafe extern "C" fn(Id, Sel, Bool) =
                std::mem::transmute(objc_msgSend as *const ());
            let set_usize_fn: unsafe extern "C" fn(Id, Sel, usize) =
                std::mem::transmute(objc_msgSend as *const ());
            let get_id_fn: unsafe extern "C" fn(Id, Sel) -> Id =
                std::mem::transmute(objc_msgSend as *const ());
            let set_ptr_fn: unsafe extern "C" fn(Id, Sel, *const c_void) =
                std::mem::transmute(objc_msgSend as *const ());
            let add_sub_fn: unsafe extern "C" fn(Id, Sel, Id, isize, Id) =
                std::mem::transmute(objc_msgSend as *const ());

            let rect = to_ns_rect(geo, x, y, w, h);
            let raw = alloc_fn(cls, sel_registerName(b"alloc\0".as_ptr() as *const c_char));
            let view = init_frame_fn(raw, sel_registerName(b"initWithFrame:\0".as_ptr() as *const c_char), rect);
            if view.is_null() {
                return Err("initWithFrame failed for TapFeedVideoView".into());
            }

            set_bool_fn(view, sel_registerName(b"setWantsLayer:\0".as_ptr() as *const c_char), to_bool(true));
            // Keep the left and top margins fixed if the window is resized before the page
            // reports the new position: NSViewMaxXMargin (4) + the margin facing the top edge.
            let mask: usize = if is_flipped(parent) { 4 | 16 } else { 4 | 8 };
            set_usize_fn(view, sel_registerName(b"setAutoresizingMask:\0".as_ptr() as *const c_char), mask);
            // Hidden until playback is active, matching Windows.
            set_bool_fn(view, sel_registerName(b"setHidden:\0".as_ptr() as *const c_char), to_bool(true));

            let layer = get_id_fn(view, sel_registerName(b"layer\0".as_ptr() as *const c_char));
            if !layer.is_null() {
                let black = CGColorGetConstantColor(kCGColorBlack);
                set_ptr_fn(layer, sel_registerName(b"setBackgroundColor:\0".as_ptr() as *const c_char), black);
            }

            // NSWindowAbove = 1
            add_sub_fn(
                parent,
                sel_registerName(b"addSubview:positioned:relativeTo:\0".as_ptr() as *const c_char),
                view,
                1,
                null::<c_void>() as Id,
            );
            Ok(view as isize)
        }
    }

    pub fn place(wid: isize, geo: WindowGeo, x: i32, y: i32, w: i32, h: i32) {
        let view = wid as Id;
        if view.is_null() {
            return;
        }
        unsafe {
            let rect = to_ns_rect(geo, x, y, w, h);
            let set_frame_fn: unsafe extern "C" fn(Id, Sel, NSRect) =
                std::mem::transmute(objc_msgSend as *const ());
            set_frame_fn(view, sel_registerName(b"setFrame:\0".as_ptr() as *const c_char), rect);
        }
    }

    pub fn show(wid: isize, visible: bool) {
        let view = wid as Id;
        if view.is_null() {
            return;
        }
        unsafe {
            let set_bool_fn: unsafe extern "C" fn(Id, Sel, Bool) =
                std::mem::transmute(objc_msgSend as *const ());
            set_bool_fn(
                view,
                sel_registerName(b"setHidden:\0".as_ptr() as *const c_char),
                to_bool(!visible),
            );
        }
    }
}

// ===========================================================================
// Linux: X11 child Window via libX11.so.6 (works on X11 and XWayland)
// ===========================================================================
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod imp {
    use super::WindowGeo;
    use std::ffi::{c_char, c_int, c_uint, c_ulong, c_void};
    use std::ptr::null;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Mutex, OnceLock};

    type ErrHandler = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;
    /// Our private X connection, and the handler that was installed before ours (GTK's).
    static OUR_DPY: AtomicUsize = AtomicUsize::new(0);
    static PREV_HANDLER: AtomicUsize = AtomicUsize::new(0);

    /// Xlib's default handler ends the whole process on any X error. An error on our own
    /// connection (a video window that is already gone) must not do that; errors on any other
    /// connection go to the handler GTK installed.
    unsafe extern "C" fn on_x_error(dpy: *mut c_void, event: *mut c_void) -> c_int {
        if dpy as usize == OUR_DPY.load(Ordering::Relaxed) {
            return 0;
        }
        match PREV_HANDLER.load(Ordering::Relaxed) {
            0 => 0,
            prev => std::mem::transmute::<usize, ErrHandler>(prev)(dpy, event),
        }
    }

    struct X11 {
        _lib: libloading::Library,
        dpy: Mutex<*mut c_void>,
        create_simple: unsafe extern "C" fn(
            *mut c_void,
            c_ulong,
            c_int,
            c_int,
            c_uint,
            c_uint,
            c_uint,
            c_ulong,
            c_ulong,
        ) -> c_ulong,
        move_resize: unsafe extern "C" fn(*mut c_void, c_ulong, c_int, c_int, c_uint, c_uint) -> c_int,
        raise: unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int,
        map_raised: unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int,
        unmap: unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int,
        sync: unsafe extern "C" fn(*mut c_void, c_int) -> c_int,
    }

    unsafe impl Send for X11 {}
    unsafe impl Sync for X11 {}

    pub fn init_threads() {
        unsafe {
            if let Ok(lib) = libloading::Library::new("libX11.so.6") {
                if let Ok(init) = lib.get::<unsafe extern "C" fn() -> c_int>(b"XInitThreads\0") {
                    let _ = init();
                }
                std::mem::forget(lib);
            }
        }
    }

    fn x11() -> Result<&'static X11, String> {
        static X: OnceLock<Result<X11, String>> = OnceLock::new();
        X.get_or_init(|| unsafe {
            let lib = libloading::Library::new("libX11.so.6")
                .map_err(|e| format!("could not load libX11.so.6: {e}"))?;
            let open_display: unsafe extern "C" fn(*const c_char) -> *mut c_void =
                *lib.get(b"XOpenDisplay\0").map_err(|e| e.to_string())?;
            let create_simple = *lib.get(b"XCreateSimpleWindow\0").map_err(|e| e.to_string())?;
            let move_resize = *lib.get(b"XMoveResizeWindow\0").map_err(|e| e.to_string())?;
            let raise = *lib.get(b"XRaiseWindow\0").map_err(|e| e.to_string())?;
            let map_raised = *lib.get(b"XMapRaised\0").map_err(|e| e.to_string())?;
            let unmap = *lib.get(b"XUnmapWindow\0").map_err(|e| e.to_string())?;
            let sync = *lib.get(b"XSync\0").map_err(|e| e.to_string())?;
            let set_handler: unsafe extern "C" fn(Option<ErrHandler>) -> Option<ErrHandler> =
                *lib.get(b"XSetErrorHandler\0").map_err(|e| e.to_string())?;

            let dpy = open_display(null());
            if dpy.is_null() {
                return Err("XOpenDisplay failed (ensure DISPLAY / XWayland is available)".into());
            }
            OUR_DPY.store(dpy as usize, Ordering::Relaxed);
            let prev = set_handler(Some(on_x_error));
            PREV_HANDLER.store(prev.map_or(0, |f| f as usize), Ordering::Relaxed);
            Ok(X11 {
                _lib: lib,
                dpy: Mutex::new(dpy),
                create_simple,
                move_resize,
                raise,
                map_raised,
                unmap,
                sync,
            })
        })
        .as_ref()
        .map_err(Clone::clone)
    }

    pub fn create(geo: WindowGeo, x: i32, y: i32, w: i32, h: i32) -> Result<isize, String> {
        let api = x11()?;
        let dpy = *api.dpy.lock().unwrap();
        let xid = unsafe {
            let win = (api.create_simple)(
                dpy,
                geo.parent as c_ulong,
                x,
                y,
                w.max(1) as c_uint,
                h.max(1) as c_uint,
                0,
                0,
                0,
            );
            // XSync, not XFlush: mpv attaches over its own connection, so the server must have
            // processed the create before this returns.
            (api.sync)(dpy, 0);
            win
        };
        if xid == 0 {
            return Err("XCreateSimpleWindow failed for the video area".into());
        }
        Ok(xid as isize)
    }

    pub fn place(wid: isize, _geo: WindowGeo, x: i32, y: i32, w: i32, h: i32) {
        let Ok(api) = x11() else { return };
        let dpy = *api.dpy.lock().unwrap();
        unsafe {
            (api.move_resize)(dpy, wid as c_ulong, x, y, w.max(1) as c_uint, h.max(1) as c_uint);
            (api.raise)(dpy, wid as c_ulong);
            (api.sync)(dpy, 0);
        }
    }

    pub fn show(wid: isize, visible: bool) {
        let Ok(api) = x11() else { return };
        let dpy = *api.dpy.lock().unwrap();
        unsafe {
            if visible {
                (api.map_raised)(dpy, wid as c_ulong);
            } else {
                (api.unmap)(dpy, wid as c_ulong);
            }
            (api.sync)(dpy, 0);
        }
    }
}
