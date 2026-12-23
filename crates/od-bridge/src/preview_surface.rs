//! Zero-copy Android `ANativeWindow` / `SurfaceProducer` preview surface writer.
//!
//! Kotlin registers a Flutter `TextureRegistry.SurfaceProducer` (`HardwareBuffer`
//! / `SurfaceTexture`) via JNI, handing its `android.view.Surface` to Rust.
//! Rust acquires an `ANativeWindow*` reference and writes dithered RGB24 pixels
//! directly into the locked GPU buffer as RGBA8888 without copying megabytes
//! across FRB SSE or Dart `Uint8List` / `ui.decodeImageFromPixels`.

#[cfg(target_os = "android")]
mod android {
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::ptr::{self, NonNull};
    use std::sync::{Mutex, OnceLock};

    const WINDOW_FORMAT_RGBA_8888: i32 = 1;

    #[repr(C)]
    struct ANativeWindow {
        _private: [u8; 0],
    }

    #[repr(C)]
    struct ANativeWindowBuffer {
        width: i32,
        height: i32,
        stride: i32,
        format: i32,
        bits: *mut c_void,
        reserved: [u32; 6],
    }

    #[link(name = "android")]
    unsafe extern "C" {
        fn ANativeWindow_fromSurface(env: *mut c_void, surface: *mut c_void) -> *mut ANativeWindow;
        fn ANativeWindow_release(window: *mut ANativeWindow);
        fn ANativeWindow_setBuffersGeometry(
            window: *mut ANativeWindow,
            width: i32,
            height: i32,
            format: i32,
        ) -> i32;
        fn ANativeWindow_lock(
            window: *mut ANativeWindow,
            out_buffer: *mut ANativeWindowBuffer,
            in_out_dirty_bounds: *mut c_void,
        ) -> i32;
        fn ANativeWindow_unlockAndPost(window: *mut ANativeWindow) -> i32;
    }

    struct NativeWindowHandle {
        win: NonNull<ANativeWindow>,
        configured_geom: Option<(u16, u16)>,
    }

    // SAFETY: ANativeWindow is thread-safe when synchronized externally; all
    // accesses are serialized by the global `SURFACES` mutex.
    unsafe impl Send for NativeWindowHandle {}

    impl Drop for NativeWindowHandle {
        fn drop(&mut self) {
            // SAFETY: handle was obtained from `ANativeWindow_fromSurface` and
            // is released exactly once on drop.
            unsafe {
                ANativeWindow_release(self.win.as_ptr());
            }
        }
    }

    fn surfaces() -> &'static Mutex<HashMap<u64, NativeWindowHandle>> {
        static SURFACES: OnceLock<Mutex<HashMap<u64, NativeWindowHandle>>> = OnceLock::new();
        SURFACES.get_or_init(|| Mutex::new(HashMap::new()))
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_opendisplay_opendisplay_1studio_PreviewSurfaceNativeBridge_nativeRegisterSurface(
        env: *mut c_void,
        _class: *mut c_void,
        surface_id: i64,
        surface: *mut c_void,
    ) -> i32 {
        if surface_id < 0 || env.is_null() || surface.is_null() {
            return 0;
        }
        // SAFETY: `env` and `surface` are valid JNI arguments from Android.
        let win = unsafe { ANativeWindow_fromSurface(env, surface) };
        let Some(nn) = NonNull::new(win) else {
            return 0;
        };
        let mut map = surfaces().lock().unwrap_or_else(|e| e.into_inner());
        map.insert(
            surface_id as u64,
            NativeWindowHandle {
                win: nn,
                configured_geom: None,
            },
        );
        1
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_opendisplay_opendisplay_1studio_PreviewSurfaceNativeBridge_nativeUnregisterSurface(
        _env: *mut c_void,
        _class: *mut c_void,
        surface_id: i64,
    ) {
        if surface_id < 0 {
            return;
        }
        let mut map = surfaces().lock().unwrap_or_else(|e| e.into_inner());
        map.remove(&(surface_id as u64));
    }

    pub(crate) fn write_rgb_to_surface(
        surface_id: u64,
        width: u16,
        height: u16,
        rgb: &[u8],
    ) -> Result<(), String> {
        let w = usize::from(width);
        let h = usize::from(height);
        let expected = w
            .checked_mul(h)
            .and_then(|px| px.checked_mul(3))
            .ok_or_else(|| "preview surface dimension overflow".to_owned())?;
        if rgb.len() != expected {
            return Err(format!(
                "preview RGB length {} does not match {}x{}x3 ({expected})",
                rgb.len(),
                width,
                height
            ));
        }

        let mut map = surfaces().lock().unwrap_or_else(|e| e.into_inner());
        let handle = map
            .get_mut(&surface_id)
            .ok_or_else(|| format!("preview surface {surface_id} is not registered"))?;
        let win = handle.win.as_ptr();

        if handle.configured_geom != Some((width, height)) {
            // SAFETY: `win` is a live ANativeWindow held under the mutex.
            let geom_rc = unsafe {
                ANativeWindow_setBuffersGeometry(
                    win,
                    i32::from(width),
                    i32::from(height),
                    WINDOW_FORMAT_RGBA_8888,
                )
            };
            if geom_rc != 0 {
                return Err(format!(
                    "ANativeWindow_setBuffersGeometry failed ({geom_rc})"
                ));
            }
            handle.configured_geom = Some((width, height));
        }

        let mut buf = ANativeWindowBuffer {
            width: 0,
            height: 0,
            stride: 0,
            format: 0,
            bits: ptr::null_mut(),
            reserved: [0; 6],
        };
        // SAFETY: `win` is valid and `buf` is stack-allocated.
        let lock_rc = unsafe { ANativeWindow_lock(win, &mut buf, ptr::null_mut()) };
        if lock_rc != 0 {
            return Err(format!("ANativeWindow_lock failed ({lock_rc})"));
        }

        let write_result = (|| -> Result<(), String> {
            if buf.bits.is_null() {
                return Err("ANativeWindow_lock returned null bits".to_owned());
            }
            let buf_w = usize::try_from(buf.width).unwrap_or(0);
            let buf_h = usize::try_from(buf.height).unwrap_or(0);
            let stride = usize::try_from(buf.stride).unwrap_or(0);
            if buf_w < w || buf_h < h || stride < w {
                return Err(format!(
                    "locked surface {buf_w}x{buf_h} (stride {stride}) smaller than {w}x{h}"
                ));
            }
            let dst_base = buf.bits.cast::<u8>();
            let row_rgb_bytes = w * 3;
            let row_dst_bytes = stride * 4;
            for y in 0..h {
                let src_row = &rgb[y * row_rgb_bytes..(y + 1) * row_rgb_bytes];
                // SAFETY: `y < h <= buf_h` and `w <= stride`; `buf.bits` is valid
                // for `buf_h * stride * 4` bytes until `ANativeWindow_unlockAndPost`.
                let dst_row = unsafe {
                    std::slice::from_raw_parts_mut(dst_base.add(y * row_dst_bytes), w * 4)
                };
                for (src_px, dst_px) in src_row
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
                {
                    dst_px[0] = src_px[0];
                    dst_px[1] = src_px[1];
                    dst_px[2] = src_px[2];
                    dst_px[3] = 255;
                }
            }
            Ok(())
        })();

        // SAFETY: `ANativeWindow_lock` succeeded, so we must always unlock & post.
        let post_rc = unsafe { ANativeWindow_unlockAndPost(win) };
        write_result?;
        if post_rc != 0 {
            return Err(format!("ANativeWindow_unlockAndPost failed ({post_rc})"));
        }
        Ok(())
    }
}

#[cfg(target_os = "android")]
pub(crate) use android::write_rgb_to_surface;

#[cfg(not(target_os = "android"))]
pub(crate) fn write_rgb_to_surface(
    _surface_id: u64,
    _width: u16,
    _height: u16,
    _rgb: &[u8],
) -> Result<(), String> {
    Err("native preview surface is only supported on Android".to_owned())
}
