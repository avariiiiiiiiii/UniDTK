//! JNI bridge between Rust core and Android Kotlin services (`UniDtkBridge`, `UniDtkVpnService`).
//!
//! Initialized once inside `JNI_OnLoad` on ART's app-classloader thread so `GlobalRef` handles
//! to `UniDtkBridge` and `UniDtkVpnService` classes are cached up front — background Rust
//! threads attached via `AttachCurrentThread` can then invoke every `@JvmStatic` bridge method
//! reliably without `ClassNotFoundException`.

#![cfg(target_os = "android")]

use std::ffi::{c_char, c_void, CStr};
use std::ptr;
use std::sync::{Arc, OnceLock};

use rune_core::android_ffi::{
    jboolean, jbyte, jbyteArray, jclass, jint, jlong, jmethodID, jobject, jstring, jvalue,
    JNIEnv, JNINativeMethod, JavaVM, JNI_EDETACHED, JNI_FALSE, JNI_OK, JNI_TRUE, JNI_VERSION_1_6,
};
use unidtk_api::android_bridge::{AndroidPlatform, ProtectSocketFn};

struct JniBridgeState {
    vm: *mut JavaVM,
    bridge_cls: jclass,      // GlobalRef to com/unidtk/launcher/UniDtkBridge
    vpn_service_cls: jclass, // GlobalRef to com/unidtk/launcher/UniDtkVpnService
}

// SAFETY: `JavaVM*` and JNI `GlobalRef` class handles are process-wide and thread-safe per JNI spec.
unsafe impl Send for JniBridgeState {}
unsafe impl Sync for JniBridgeState {}

static JNI_STATE: OnceLock<Arc<JniBridgeState>> = OnceLock::new();

/// Attaches the current thread to ART if needed, runs `f(env)`, and detaches on exit if this
/// call performed the attach.
unsafe fn with_env<R>(vm: *mut JavaVM, default: R, f: impl FnOnce(*mut JNIEnv) -> R) -> R {
    if vm.is_null() {
        return default;
    }
    let Some(get_env) = (**vm).GetEnv else {
        return default;
    };
    let mut env_ptr: *mut c_void = ptr::null_mut();
    let rc = get_env(vm, &mut env_ptr, JNI_VERSION_1_6);
    let mut attached_here = false;
    if rc == JNI_EDETACHED {
        let Some(attach) = (**vm).AttachCurrentThread else {
            return default;
        };
        if attach(vm, &mut env_ptr, ptr::null_mut()) != JNI_OK {
            return default;
        }
        attached_here = true;
    } else if rc != JNI_OK {
        return default;
    }
    if env_ptr.is_null() {
        if attached_here {
            if let Some(detach) = (**vm).DetachCurrentThread {
                let _ = detach(vm);
            }
        }
        return default;
    }
    let env = env_ptr.cast::<JNIEnv>();
    let out = f(env);
    clear_exception(env);
    if attached_here {
        if let Some(detach) = (**vm).DetachCurrentThread {
            let _ = detach(vm);
        }
    }
    out
}

unsafe fn clear_exception(env: *mut JNIEnv) {
    if let Some(occurred) = (**env).ExceptionOccurred {
        let ex = occurred(env);
        if !ex.is_null() {
            if let Some(clear) = (**env).ExceptionClear {
                clear(env);
            }
            if let Some(del) = (**env).DeleteLocalRef {
                del(env, ex);
            }
        }
    }
}

unsafe fn delete_local(env: *mut JNIEnv, obj: jobject) {
    if !obj.is_null() {
        if let Some(del) = (**env).DeleteLocalRef {
            del(env, obj);
        }
    }
}

/// Converts a Rust `&str` to a JNI UTF-16 `jstring` (handles Cyrillic & full Unicode cleanly).
unsafe fn to_jstring(env: *mut JNIEnv, s: &str) -> jstring {
    let Some(new_str) = (**env).NewString else {
        return ptr::null_mut();
    };
    let utf16: Vec<u16> = s.encode_utf16().collect();
    new_str(env, utf16.as_ptr(), utf16.len() as i32)
}

/// Reads a JNI `jstring` as UTF-16 into a Rust `String` without freeing the `jstring` itself.
unsafe fn from_jstring(env: *mut JNIEnv, s: jstring) -> String {
    if s.is_null() {
        return String::new();
    }
    let (Some(get_len), Some(get_chars), Some(rel_chars)) = (
        (**env).GetStringLength,
        (**env).GetStringChars,
        (**env).ReleaseStringChars,
    ) else {
        return String::new();
    };
    let len = get_len(env, s);
    if len <= 0 {
        return String::new();
    }
    let ptr = get_chars(env, s, ptr::null_mut());
    if ptr.is_null() {
        clear_exception(env);
        return String::new();
    }
    let slice = std::slice::from_raw_parts(ptr, len as usize);
    let out = String::from_utf16_lossy(slice);
    rel_chars(env, s, ptr);
    out
}

unsafe fn from_jbyte_array(env: *mut JNIEnv, arr: jbyteArray) -> Option<Vec<u8>> {
    if arr.is_null() {
        return None;
    }
    let (Some(get_len), Some(get_region)) = ((**env).GetArrayLength, (**env).GetByteArrayRegion)
    else {
        return None;
    };
    let len = get_len(env, arr);
    if len < 0 {
        return None;
    }
    let mut out = vec![0u8; len as usize];
    if len > 0 {
        get_region(env, arr, 0, len, out.as_mut_ptr() as *mut jbyte);
    }
    clear_exception(env);
    Some(out)
}

unsafe fn static_method(
    env: *mut JNIEnv,
    cls: jclass,
    name: &CStr,
    sig: &CStr,
) -> Option<jmethodID> {
    let get = (**env).GetStaticMethodID?;
    let mid = get(env, cls, name.as_ptr(), sig.as_ptr());
    if mid.is_null() {
        clear_exception(env);
        None
    } else {
        Some(mid)
    }
}

/// Calls a `@JvmStatic` method returning `String` on `UniDtkBridge`.
fn call_static_string(state: &JniBridgeState, name: &CStr, sig: &CStr, args: &[jvalue]) -> String {
    unsafe {
        with_env(state.vm, String::new(), |env| {
            let Some(mid) = static_method(env, state.bridge_cls, name, sig) else {
                return String::new();
            };
            let Some(call) = (**env).CallStaticObjectMethodA else {
                return String::new();
            };
            let obj = call(env, state.bridge_cls, mid, args.as_ptr());
            clear_exception(env);
            let out = from_jstring(env, obj);
            delete_local(env, obj);
            out
        })
    }
}

/// Calls a `@JvmStatic` method returning `boolean` on `UniDtkBridge`.
fn call_static_bool(state: &JniBridgeState, name: &CStr, sig: &CStr, args: &[jvalue]) -> bool {
    unsafe {
        with_env(state.vm, false, |env| {
            let Some(mid) = static_method(env, state.bridge_cls, name, sig) else {
                return false;
            };
            let Some(call) = (**env).CallStaticBooleanMethodA else {
                return false;
            };
            let v = call(env, state.bridge_cls, mid, args.as_ptr());
            clear_exception(env);
            v != JNI_FALSE
        })
    }
}

/// Calls a `@JvmStatic` method returning `long` on `UniDtkBridge`.
fn call_static_long(state: &JniBridgeState, name: &CStr, sig: &CStr, args: &[jvalue]) -> i64 {
    unsafe {
        with_env(state.vm, 0, |env| {
            let Some(mid) = static_method(env, state.bridge_cls, name, sig) else {
                return 0;
            };
            let Some(call) = (**env).CallStaticLongMethodA else {
                return 0;
            };
            let v = call(env, state.bridge_cls, mid, args.as_ptr());
            clear_exception(env);
            v
        })
    }
}

struct JniPlatform {
    state: Arc<JniBridgeState>,
}

impl AndroidPlatform for JniPlatform {
    fn paths_json(&self) -> String {
        call_static_string(&self.state, c"getPathsJson", c"()Ljava/lang/String;", &[])
    }

    fn list_apps_json(&self) -> String {
        call_static_string(&self.state, c"listAppsJson", c"()Ljava/lang/String;", &[])
    }

    fn apps_revision(&self) -> u64 {
        call_static_long(&self.state, c"getAppsRevision", c"()J", &[]).max(0) as u64
    }

    fn app_icon_rgba(&self, component: &str, size_px: u32) -> Option<Vec<u8>> {
        unsafe {
            with_env(self.state.vm, None, |env| {
                let mid = static_method(
                    env,
                    self.state.bridge_cls,
                    c"getAppIconRgba",
                    c"(Ljava/lang/String;I)[B",
                )?;
                let call = (**env).CallStaticObjectMethodA?;
                let jcomp = to_jstring(env, component);
                let args = [jvalue { l: jcomp }, jvalue { i: size_px as jint }];
                let arr = call(env, self.state.bridge_cls, mid, args.as_ptr());
                delete_local(env, jcomp);
                clear_exception(env);
                let bytes = from_jbyte_array(env, arr);
                delete_local(env, arr);
                bytes
            })
        }
    }

    fn launch_app(&self, component: &str) -> bool {
        unsafe {
            with_env(self.state.vm, false, |env| {
                let Some(mid) = static_method(
                    env,
                    self.state.bridge_cls,
                    c"launchApp",
                    c"(Ljava/lang/String;)Z",
                ) else {
                    return false;
                };
                let Some(call) = (**env).CallStaticBooleanMethodA else {
                    return false;
                };
                let js = to_jstring(env, component);
                let args = [jvalue { l: js }];
                let ok = call(env, self.state.bridge_cls, mid, args.as_ptr()) != JNI_FALSE;
                delete_local(env, js);
                clear_exception(env);
                ok
            })
        }
    }

    fn open_app_info(&self, package: &str) -> bool {
        unsafe {
            with_env(self.state.vm, false, |env| {
                let Some(mid) = static_method(
                    env,
                    self.state.bridge_cls,
                    c"openAppInfo",
                    c"(Ljava/lang/String;)Z",
                ) else {
                    return false;
                };
                let Some(call) = (**env).CallStaticBooleanMethodA else {
                    return false;
                };
                let js = to_jstring(env, package);
                let args = [jvalue { l: js }];
                let ok = call(env, self.state.bridge_cls, mid, args.as_ptr()) != JNI_FALSE;
                delete_local(env, js);
                clear_exception(env);
                ok
            })
        }
    }

    fn uninstall_app(&self, package: &str) -> bool {
        unsafe {
            with_env(self.state.vm, false, |env| {
                let Some(mid) = static_method(
                    env,
                    self.state.bridge_cls,
                    c"uninstallApp",
                    c"(Ljava/lang/String;)Z",
                ) else {
                    return false;
                };
                let Some(call) = (**env).CallStaticBooleanMethodA else {
                    return false;
                };
                let js = to_jstring(env, package);
                let args = [jvalue { l: js }];
                let ok = call(env, self.state.bridge_cls, mid, args.as_ptr()) != JNI_FALSE;
                delete_local(env, js);
                clear_exception(env);
                ok
            })
        }
    }

    fn get_volume_json(&self) -> String {
        call_static_string(&self.state, c"getVolumeJson", c"()Ljava/lang/String;", &[])
    }

    fn set_volume(&self, level: i32) -> bool {
        call_static_bool(&self.state, c"setVolume", c"(I)Z", &[jvalue { i: level }])
    }

    fn set_muted(&self, muted: bool) -> bool {
        call_static_bool(
            &self.state,
            c"setMuted",
            c"(Z)Z",
            &[jvalue {
                z: if muted { JNI_TRUE } else { JNI_FALSE },
            }],
        )
    }

    fn get_network_json(&self) -> String {
        call_static_string(
            &self.state,
            c"getNetworkJson",
            c"()Ljava/lang/String;",
            &[],
        )
    }

    fn get_location_json(&self) -> String {
        call_static_string(
            &self.state,
            c"getLocationJson",
            c"()Ljava/lang/String;",
            &[],
        )
    }

    fn get_wallpaper_bytes(&self) -> Option<Vec<u8>> {
        unsafe {
            with_env(self.state.vm, None, |env| {
                let mid = static_method(env, self.state.bridge_cls, c"getWallpaperBytes", c"()[B")?;
                let call = (**env).CallStaticObjectMethodA?;
                let arr = call(env, self.state.bridge_cls, mid, ptr::null());
                clear_exception(env);
                let bytes = from_jbyte_array(env, arr);
                delete_local(env, arr);
                bytes
            })
        }
    }

    fn pick_custom_wallpaper(&self) -> bool {
        call_static_bool(&self.state, c"pickCustomWallpaper", c"()Z", &[])
    }

    fn clear_custom_wallpaper(&self) -> bool {
        call_static_bool(&self.state, c"clearCustomWallpaper", c"()Z", &[])
    }

    fn open_file_external(&self, path: &str) -> bool {
        unsafe {
            with_env(self.state.vm, false, |env| {
                let Some(mid) = static_method(
                    env,
                    self.state.bridge_cls,
                    c"openFileExternal",
                    c"(Ljava/lang/String;)Z",
                ) else {
                    return false;
                };
                let Some(call) = (**env).CallStaticBooleanMethodA else {
                    return false;
                };
                let js = to_jstring(env, path);
                let args = [jvalue { l: js }];
                let ok = call(env, self.state.bridge_cls, mid, args.as_ptr()) != JNI_FALSE;
                delete_local(env, js);
                clear_exception(env);
                ok
            })
        }
    }

    fn has_all_files_access(&self) -> bool {
        call_static_bool(&self.state, c"hasAllFilesAccess", c"()Z", &[])
    }

    fn request_all_files_access(&self) -> bool {
        call_static_bool(&self.state, c"requestAllFilesAccess", c"()Z", &[])
    }

    fn get_clipboard_text(&self) -> String {
        call_static_string(
            &self.state,
            c"getClipboardText",
            c"()Ljava/lang/String;",
            &[],
        )
    }

    fn set_clipboard_text(&self, text: &str) -> bool {
        unsafe {
            with_env(self.state.vm, false, |env| {
                let Some(mid) = static_method(
                    env,
                    self.state.bridge_cls,
                    c"setClipboardText",
                    c"(Ljava/lang/String;)Z",
                ) else {
                    return false;
                };
                let Some(call) = (**env).CallStaticBooleanMethodA else {
                    return false;
                };
                let js = to_jstring(env, text);
                let args = [jvalue { l: js }];
                let ok = call(env, self.state.bridge_cls, mid, args.as_ptr()) != JNI_FALSE;
                delete_local(env, js);
                clear_exception(env);
                ok
            })
        }
    }

    // -- OTA updates (self-update) --

    fn app_version_code(&self) -> u32 {
        call_static_long(&self.state, c"getAppVersionCode", c"()J", &[])
            .clamp(0, i64::from(u32::MAX)) as u32
    }

    fn can_request_package_installs(&self) -> bool {
        call_static_bool(
            &self.state,
            c"canRequestPackageInstalls",
            c"()Z",
            &[],
        )
    }

    fn install_apk(&self, path: &str) -> Result<String, String> {
        let reply = unsafe {
            with_env(self.state.vm, String::new(), |env| {
                let Some(mid) = static_method(
                    env,
                    self.state.bridge_cls,
                    c"installApk",
                    c"(Ljava/lang/String;)Ljava/lang/String;",
                ) else {
                    return "error:installApk method missing".into();
                };
                let Some(call) = (**env).CallStaticObjectMethodA else {
                    return "error:CallStaticObjectMethodA missing".into();
                };
                let js = to_jstring(env, path);
                let args = [jvalue { l: js }];
                let res = call(env, self.state.bridge_cls, mid, args.as_ptr());
                delete_local(env, js);
                clear_exception(env);
                let out = from_jstring(env, res);
                delete_local(env, res);
                out
            })
        };
        if let Some(err) = reply.strip_prefix("error:") {
            Err(if err.is_empty() {
                reply.clone()
            } else {
                err.to_string()
            })
        } else if reply.is_empty() {
            Err("android bridge unavailable".into())
        } else {
            Ok(reply)
        }
    }

    fn start_vpn(&self, config_json: &str) -> String {
        unsafe {
            with_env(self.state.vm, "error:jni unavailable".into(), |env| {
                let Some(mid) = static_method(
                    env,
                    self.state.bridge_cls,
                    c"startVpn",
                    c"(Ljava/lang/String;)Ljava/lang/String;",
                ) else {
                    return "error:startVpn method missing".into();
                };
                let Some(call) = (**env).CallStaticObjectMethodA else {
                    return "error:CallStaticObjectMethodA missing".into();
                };
                let js = to_jstring(env, config_json);
                let args = [jvalue { l: js }];
                let res = call(env, self.state.bridge_cls, mid, args.as_ptr());
                delete_local(env, js);
                clear_exception(env);
                let out = from_jstring(env, res);
                delete_local(env, res);
                out
            })
        }
    }

    fn stop_vpn(&self) -> String {
        call_static_string(&self.state, c"stopVpn", c"()Ljava/lang/String;", &[])
    }

    fn is_vpn_running(&self) -> bool {
        call_static_bool(&self.state, c"isVpnRunning", c"()Z", &[])
    }

    fn update_media_playback(
        &self,
        title: &str,
        artist: &str,
        playing: bool,
        duration_ms: i64,
        position_ms: i64,
    ) {
        unsafe {
            with_env(self.state.vm, (), |env| {
                let Some(mid) = static_method(
                    env,
                    self.state.bridge_cls,
                    c"updateMediaPlayback",
                    c"(Ljava/lang/String;Ljava/lang/String;ZJJ)V",
                ) else {
                    return;
                };
                let Some(call) = (**env).CallStaticVoidMethodA else {
                    return;
                };
                let jtitle = to_jstring(env, title);
                let jartist = to_jstring(env, artist);
                let args = [
                    jvalue { l: jtitle },
                    jvalue { l: jartist },
                    jvalue {
                        z: if playing { JNI_TRUE } else { JNI_FALSE },
                    },
                    jvalue { j: duration_ms as jlong },
                    jvalue { j: position_ms as jlong },
                ];
                call(env, self.state.bridge_cls, mid, args.as_ptr());
                delete_local(env, jtitle);
                delete_local(env, jartist);
                clear_exception(env);
            });
        }
    }

    fn stop_media_service(&self) {
        unsafe {
            with_env(self.state.vm, (), |env| {
                let Some(mid) =
                    static_method(env, self.state.bridge_cls, c"stopMediaService", c"()V")
                else {
                    return;
                };
                if let Some(call) = (**env).CallStaticVoidMethodA {
                    call(env, self.state.bridge_cls, mid, ptr::null());
                }
                clear_exception(env);
            });
        }
    }
}

// ---------------------------------------------------------------------------
// Kotlin -> Rust native callbacks (`RegisterNatives`)
// ---------------------------------------------------------------------------

unsafe extern "system" fn native_on_system_event(
    env: *mut JNIEnv,
    _cls: jclass,
    event_j: jstring,
    payload_j: jstring,
) {
    let _ = std::panic::catch_unwind(|| {
        let event = from_jstring(env, event_j);
        let payload_str = from_jstring(env, payload_j);
        let payload: serde_json::Value =
            serde_json::from_str(&payload_str).unwrap_or(serde_json::Value::Null);
        match event.as_str() {
            "volume-changed" => unidtk_api::emit("android-volume-changed", payload),
            "apps-changed" => unidtk_api::emit("android-apps-changed", payload),
            "wallpaper-changed" => unidtk_api::emit("display-changed", payload),
            "home-pressed" => unidtk_api::emit("android-home-pressed", payload),
            "vpn-state" => unidtk_api::emit("android-vpn-state", payload),
            "media-control" => unidtk_api::emit("android-media-control", payload),
            other => unidtk_api::emit(other, payload),
        }
    });
}

struct GlobalServiceRef {
    vm: *mut JavaVM,
    obj: jobject,
    protect_mid: jmethodID,
}

unsafe impl Send for GlobalServiceRef {}
unsafe impl Sync for GlobalServiceRef {}

impl Drop for GlobalServiceRef {
    fn drop(&mut self) {
        unsafe {
            with_env(self.vm, (), |env| {
                if let Some(del) = (**env).DeleteGlobalRef {
                    del(env, self.obj);
                }
            });
        }
    }
}

unsafe extern "system" fn native_start_vpn_core(
    env: *mut JNIEnv,
    _this: jobject,
    config_j: jstring,
    tun_fd: jint,
    service_obj: jobject,
) -> jint {
    std::panic::catch_unwind(|| {
        let Some(state) = JNI_STATE.get() else {
            return -1;
        };
        let config_json = from_jstring(env, config_j);
        if config_json.is_empty() || tun_fd <= 0 || service_obj.is_null() {
            return -1;
        }
        let (Some(new_global), Some(get_mid)) = ((**env).NewGlobalRef, (**env).GetMethodID) else {
            return -1;
        };
        let global_obj = new_global(env, service_obj);
        if global_obj.is_null() {
            clear_exception(env);
            return -1;
        }
        let protect_mid = get_mid(
            env,
            state.vpn_service_cls,
            c"protectSocket".as_ptr(),
            c"(I)Z".as_ptr(),
        );
        if protect_mid.is_null() {
            clear_exception(env);
            if let Some(del) = (**env).DeleteGlobalRef {
                del(env, global_obj);
            }
            return -1;
        }
        let svc = Arc::new(GlobalServiceRef {
            vm: state.vm,
            obj: global_obj,
            protect_mid,
        });
        let protect: ProtectSocketFn = Box::new(move |fd: i32| {
            let svc = svc.clone();
            unsafe {
                with_env(svc.vm, false, |env| {
                    let Some(call) = (**env).CallBooleanMethodA else {
                        return false;
                    };
                    let args = [jvalue { i: fd as jint }];
                    let ok = call(env, svc.obj, svc.protect_mid, args.as_ptr()) != JNI_FALSE;
                    clear_exception(env);
                    ok
                })
            }
        });
        match unidtk_api::android_bridge::invoke_vpn_core_start(&config_json, tun_fd, protect) {
            Ok(()) => 0,
            Err(err) => {
                unidtk_api::log(format!("android-vpn: start core failed: {err}"));
                -1
            }
        }
    })
    .unwrap_or(-1)
}

unsafe extern "system" fn native_stop_vpn_core(_env: *mut JNIEnv, _this: jobject) {
    let _ = std::panic::catch_unwind(|| {
        unidtk_api::android_bridge::invoke_vpn_core_stop();
    });
}

fn jni_method(name: &'static CStr, sig: &'static CStr, fn_ptr: *mut c_void) -> JNINativeMethod {
    JNINativeMethod {
        name: name.as_ptr() as *mut c_char,
        signature: sig.as_ptr() as *mut c_char,
        fnPtr: fn_ptr,
    }
}

/// Initializes JNI bridge state, caches class `GlobalRef`s, registers Kotlin->Rust callbacks,
/// configures `unidtk_api::paths`, and installs `unidtk_api::android_bridge::AndroidPlatform`.
///
/// Must be called from `JNI_OnLoad` while ART's app classloader is active.
pub unsafe fn init_from_jni_on_load(vm_raw: *mut c_void) -> bool {
    if vm_raw.is_null() {
        return false;
    }
    let vm = vm_raw.cast::<JavaVM>();
    let mut env_ptr: *mut c_void = ptr::null_mut();
    let Some(get_env) = (**vm).GetEnv else {
        return false;
    };
    if get_env(vm, &mut env_ptr, JNI_VERSION_1_6) != JNI_OK || env_ptr.is_null() {
        return false;
    }
    let env = env_ptr.cast::<JNIEnv>();
    let (Some(find_cls), Some(new_global), Some(reg_natives)) = (
        (**env).FindClass,
        (**env).NewGlobalRef,
        (**env).RegisterNatives,
    ) else {
        return false;
    };

    let local_bridge = find_cls(env, c"com/unidtk/launcher/UniDtkBridge".as_ptr());
    if local_bridge.is_null() {
        clear_exception(env);
        return false;
    }
    let bridge_cls = new_global(env, local_bridge);
    delete_local(env, local_bridge);

    let local_vpn = find_cls(env, c"com/unidtk/launcher/UniDtkVpnService".as_ptr());
    let vpn_service_cls = if !local_vpn.is_null() {
        let g = new_global(env, local_vpn);
        delete_local(env, local_vpn);
        g
    } else {
        clear_exception(env);
        ptr::null_mut()
    };

    let bridge_methods = [jni_method(
        c"nativeOnSystemEvent",
        c"(Ljava/lang/String;Ljava/lang/String;)V",
        native_on_system_event as *const () as *mut c_void,
    )];
    let _ = reg_natives(
        env,
        bridge_cls,
        bridge_methods.as_ptr(),
        bridge_methods.len() as jint,
    );
    clear_exception(env);

    if !vpn_service_cls.is_null() {
        let vpn_methods = [
            jni_method(
                c"nativeStartVpnCore",
                c"(Ljava/lang/String;ILjava/lang/Object;)I",
                native_start_vpn_core as *const () as *mut c_void,
            ),
            jni_method(
                c"nativeStopVpnCore",
                c"()V",
                native_stop_vpn_core as *const () as *mut c_void,
            ),
        ];
        let _ = reg_natives(
            env,
            vpn_service_cls,
            vpn_methods.as_ptr(),
            vpn_methods.len() as jint,
        );
        clear_exception(env);
    }

    let state = Arc::new(JniBridgeState {
        vm,
        bridge_cls,
        vpn_service_cls,
    });
    let _ = JNI_STATE.set(state.clone());

    let platform = Arc::new(JniPlatform { state });
    let paths_raw = platform.paths_json();
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&paths_raw) {
        let files_dir = v.get("filesDir").and_then(|s| s.as_str()).unwrap_or("");
        let cache_dir = v.get("cacheDir").and_then(|s| s.as_str()).unwrap_or("");
        let native_lib_dir = v
            .get("nativeLibDir")
            .and_then(|s| s.as_str())
            .unwrap_or("");
        if !files_dir.is_empty() {
            unidtk_api::paths::init_android_paths(
                std::path::PathBuf::from(files_dir),
                std::path::PathBuf::from(if cache_dir.is_empty() {
                    files_dir
                } else {
                    cache_dir
                }),
                std::path::PathBuf::from(native_lib_dir),
            );
        }
    }
    unidtk_api::android_bridge::install_platform(platform);
    true
}
