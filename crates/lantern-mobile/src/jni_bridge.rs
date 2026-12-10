use std::sync::{Arc, Mutex};

use jni::objects::{GlobalRef, JByteArray, JClass, JObject, JString, JValue};
use jni::sys::{jboolean, jint, JNI_FALSE, JNI_TRUE};
use jni::{JNIEnv, JavaVM};
use once_cell::sync::OnceCell;

use lantern_net::turn::TurnConfig;

use crate::session::{CreateRoomParams, JoinParams, MobileEngine, SessionCallback};

static ENGINE: OnceCell<MobileEngine> = OnceCell::new();

fn engine() -> &'static MobileEngine {
    ENGINE.get_or_init(|| MobileEngine::new().expect("MobileEngine init"))
}

struct JniCallback {
    vm: JavaVM,
    cb_ref: GlobalRef,
    queued_events: Mutex<Vec<String>>,
}

impl SessionCallback for JniCallback {
    fn on_media_frame(&self, peer_tag: u32, kind: u8, flags: u8, codec: u8, ts_us: u64, data: &[u8]) {
        let Ok(mut env) = self.vm.attach_current_thread_permanently() else {
            return;
        };
        let Ok(arr): Result<JByteArray<'_>, _> = env.byte_array_from_slice(data) else {
            return;
        };
        let _ = env.call_method(
            self.cb_ref.as_obj(),
            "onMediaFrame",
            "(IIIIJ[B)V",
            &[
                JValue::Int(peer_tag as jint),
                JValue::Int(kind as jint),
                JValue::Int(flags as jint),
                JValue::Int(codec as jint),
                JValue::Long(ts_us as i64),
                JValue::Object(&JObject::from(arr)),
            ],
        );
        let _ = env.exception_clear();
    }

    fn on_event_json(&self, json: &str) {
        let Ok(mut env) = self.vm.attach_current_thread_permanently() else {
            self.queued_events.lock().unwrap().push(json.to_string());
            return;
        };
        if let Ok(jstr) = env.new_string(json) {
            let _ = env.call_method(
                self.cb_ref.as_obj(),
                "onEventJson",
                "(Ljava/lang/String;)V",
                &[JValue::Object(&JObject::from(jstr))],
            );
            let _ = env.exception_clear();
        }
    }
}

fn get_str(env: &mut JNIEnv, s: JString) -> String {
    env.get_string(&s).map(|j| j.into()).unwrap_or_default()
}

#[no_mangle]
pub extern "system" fn Java_com_lanternstream_android_LanternNative_init(
    _env: JNIEnv,
    _cls: JClass,
) {
    android_logger::init_once(
        android_logger::Config::default()
            .with_max_level(log::LevelFilter::Info)
            .with_tag("LanternMobile"),
    );
    let _ = engine();
}

#[no_mangle]
pub extern "system" fn Java_com_lanternstream_android_LanternNative_smartJoin(
    mut env: JNIEnv,
    _cls: JClass,
    coord_url: JString,
    code: JString,
    pin: JString,
    display_name: JString,
    public_stun: jni::sys::jboolean,
    width: jint,
    height: jint,
    fps: jint,
    bitrate_kbps: jint,
    callback: JObject,
) {
    let Ok(vm) = env.get_java_vm() else { return; };
    let Ok(cb_ref) = env.new_global_ref(callback) else { return; };
    let params = JoinParams {
        coord_url: get_str(&mut env, coord_url),
        code: get_str(&mut env, code),
        pin: get_str(&mut env, pin),
        display_name: get_str(&mut env, display_name),
        public_stun: public_stun != 0,
        req_width: width.max(320) as u32,
        req_height: height.max(240) as u32,
        req_fps: fps.max(15) as u32,
        req_bitrate_kbps: bitrate_kbps.max(500) as u32,
    };
    let cb = Arc::new(JniCallback {
        vm,
        cb_ref,
        queued_events: Mutex::new(Vec::new()),
    });
    engine().smart_join(params, cb);
}

#[no_mangle]
pub extern "system" fn Java_com_lanternstream_android_LanternNative_createRoom(
    mut env: JNIEnv,
    _cls: JClass,
    coord_url: JString,
    title: JString,
    room_mode: JString,
    pin: JString,
    display_name: JString,
    public_stun: jni::sys::jboolean,
    width: jint,
    height: jint,
    fps: jint,
    bitrate_kbps: jint,
    callback: JObject,
) {
    let Ok(vm) = env.get_java_vm() else { return; };
    let Ok(cb_ref) = env.new_global_ref(callback) else { return; };
    let params = CreateRoomParams {
        coord_url: get_str(&mut env, coord_url),
        title: get_str(&mut env, title),
        room_mode: get_str(&mut env, room_mode),
        pin: get_str(&mut env, pin),
        display_name: get_str(&mut env, display_name),
        public_stun: public_stun != 0,
        req_width: width.max(320) as u32,
        req_height: height.max(240) as u32,
        req_fps: fps.max(15) as u32,
        req_bitrate_kbps: bitrate_kbps.max(500) as u32,
    };
    let cb = Arc::new(JniCallback {
        vm,
        cb_ref,
        queued_events: Mutex::new(Vec::new()),
    });
    engine().create_room(params, cb);
}

#[no_mangle]
pub extern "system" fn Java_com_lanternstream_android_LanternNative_sendJson(
    mut env: JNIEnv,
    _cls: JClass,
    json: JString,
) -> jni::sys::jboolean {
    let s = get_str(&mut env, json);
    if engine().send_control_json(&s) { 1 } else { 0 }
}

#[no_mangle]
pub extern "system" fn Java_com_lanternstream_android_LanternNative_sendMediaFrame(
    env: JNIEnv,
    _cls: JClass,
    kind: jint,
    flags: jint,
    codec: jint,
    ts_us: jni::sys::jlong,
    data: JByteArray,
) -> jni::sys::jboolean {
    let Ok(bytes) = env.convert_byte_array(data) else {
        return 0;
    };
    if engine().send_media_frame(kind as u8, flags as u8, codec as u8, ts_us as u64, &bytes) {
        1
    } else {
        0
    }
}

#[no_mangle]
pub extern "system" fn Java_com_lanternstream_android_LanternNative_disconnect(
    _env: JNIEnv,
    _cls: JClass,
) {
    engine().disconnect();
}

#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub extern "system" fn Java_com_lanternstream_android_LanternNative_setTurnConfig(
    mut env: JNIEnv,
    _cls: JClass,
    enabled: jboolean,
    endpoint: JString,
    username: JString,
    secret: JString,
    turn_max_bitrate_kbps: jint,
    smart_probe_enabled: jboolean,
) -> jboolean {
    let cfg = TurnConfig {
        enabled: Some(enabled != 0),
        endpoint: get_str(&mut env, endpoint),
        username: get_str(&mut env, username),
        secret: get_str(&mut env, secret),
        turn_max_bitrate_kbps: (turn_max_bitrate_kbps.max(500) as u32).clamp(500, 15_000),
        smart_probe_enabled: smart_probe_enabled != 0,
    };
    if !cfg.is_valid() {
        return JNI_FALSE;
    }
    engine().set_turn_config(cfg);
    JNI_TRUE
}
