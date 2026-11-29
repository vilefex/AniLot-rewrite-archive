//! Android: Media3 / ExoPlayer. Kotlin-класс `org.aateam.anilot.PlayerBridge`
//! (`android/app/src/main/kotlin/…/PlayerBridge.kt`) владеет плеером и `ImageReader`,
//! Rust забирает RGBA-кадры из direct `ByteBuffer` через JNI.

use super::{MediaSource, PlaybackState, PlayerBackend, VideoFrame};
use crate::util::{AniError, Result};
use jni::objects::{GlobalRef, JByteBuffer, JClass, JObject, JString, JValue};
use jni::JavaVM;

fn je(e: jni::errors::Error) -> AniError {
    AniError::Unsupported(format!("JNI: {e}"))
}

const BRIDGE_CLASS: &str = "org.aateam.anilot.PlayerBridge";

pub struct Media3Backend {
    vm: JavaVM,
    bridge: GlobalRef,
}

impl Media3Backend {
    pub fn new() -> Result<Self> {
        let ctx = ndk_context::android_context();
        let vm = unsafe { JavaVM::from_raw(ctx.vm().cast()) }.map_err(je)?;
        let bridge = {
            let mut env = vm.attach_current_thread().map_err(je)?;
            let activity = unsafe { JObject::from_raw(ctx.context().cast()) };
            // Классы приложения нельзя искать через find_class из нативного потока — берём ClassLoader активности.
            let loader = env.call_method(&activity, "getClassLoader", "()Ljava/lang/ClassLoader;", &[]).map_err(je)?.l().map_err(je)?;
            let name = env.new_string(BRIDGE_CLASS).map_err(je)?;
            let cls = env
                .call_method(&loader, "loadClass", "(Ljava/lang/String;)Ljava/lang/Class;", &[JValue::Object(&name)])
                .map_err(je)?
                .l()
                .map_err(je)?;
            let obj = env
                .new_object(JClass::from(cls), "(Landroid/app/Activity;)V", &[JValue::Object(&activity)])
                .map_err(je)?;
            env.new_global_ref(obj).map_err(je)?
        };
        Ok(Media3Backend { vm, bridge })
    }

    /// Выполняет вызов в контексте присоединённого потока JVM.
    fn with_env<T>(&self, f: impl FnOnce(&mut jni::JNIEnv, &GlobalRef) -> jni::errors::Result<T>) -> Result<T> {
        let mut env = self.vm.attach_current_thread().map_err(je)?;
        f(&mut env, &self.bridge).map_err(je)
    }

    fn call_void(&self, name: &str, sig: &str, args: &[JValue]) {
        if let Err(e) = self.with_env(|env, b| env.call_method(b, name, sig, args).map(|_| ())) {
            log::warn!("PlayerBridge.{name}: {e}");
        }
    }

    fn long(&self, name: &str) -> i64 {
        self.with_env(|env, b| env.call_method(b, name, "()J", &[])?.j()).unwrap_or(0)
    }
    fn int(&self, name: &str) -> i32 {
        self.with_env(|env, b| env.call_method(b, name, "()I", &[])?.i()).unwrap_or(0)
    }
    fn flag(&self, name: &str) -> bool {
        self.with_env(|env, b| env.call_method(b, name, "()Z", &[])?.z()).unwrap_or(false)
    }
}

impl PlayerBackend for Media3Backend {
    fn name(&self) -> &'static str {
        "Media3"
    }

    fn load(&mut self, source: &MediaSource) -> Result<()> {
        let mut env = self.vm.attach_current_thread().map_err(je)?;
        let url = env.new_string(&source.url).map_err(je)?;
        let headers: String = source.headers.iter().map(|(k, v)| format!("{k}: {v}\n")).collect();
        let headers = env.new_string(headers).map_err(je)?;
        env.call_method(
            &self.bridge,
            "load",
            "(Ljava/lang/String;Ljava/lang/String;J)V",
            &[JValue::Object(&url), JValue::Object(&headers), JValue::Long((source.start * 1000.0) as i64)],
        )
        .map_err(je)?;
        Ok(())
    }

    fn play(&mut self) {
        self.call_void("play", "()V", &[]);
    }
    fn pause(&mut self) {
        self.call_void("pause", "()V", &[]);
    }
    fn seek(&mut self, secs: f64) {
        self.call_void("seek", "(J)V", &[JValue::Long((secs * 1000.0) as i64)]);
    }
    fn set_rate(&mut self, rate: f64) {
        self.call_void("setRate", "(F)V", &[JValue::Float(rate as f32)]);
    }
    fn set_volume(&mut self, volume: f64) {
        self.call_void("setVolume", "(F)V", &[JValue::Float(volume as f32)]);
    }
    fn stop(&mut self) {
        self.call_void("stop", "()V", &[]);
    }

    fn state(&mut self) -> PlaybackState {
        let error = {
            let mut env = match self.vm.attach_current_thread() {
                Ok(e) => e,
                Err(_) => return PlaybackState::default(),
            };
            match env.call_method(&self.bridge, "error", "()Ljava/lang/String;", &[]).and_then(|v| v.l()) {
                Ok(o) if !o.is_null() => env.get_string(&JString::from(o)).ok().map(|s| s.into()),
                _ => None,
            }
        };
        PlaybackState {
            position: self.long("positionMs") as f64 / 1000.0,
            duration: self.long("durationMs").max(0) as f64 / 1000.0,
            paused: self.flag("isPaused"),
            buffering: self.flag("isBuffering"),
            ended: self.flag("isEnded"),
            error,
        }
    }

    fn poll_frame(&mut self) -> Option<VideoFrame> {
        if !self.flag("pollFrame") {
            return None;
        }
        let (w, h) = (self.int("frameWidth"), self.int("frameHeight"));
        if w <= 0 || h <= 0 {
            return None;
        }
        let mut env = self.vm.attach_current_thread().ok()?;
        let obj = env.call_method(&self.bridge, "frameBuffer", "()Ljava/nio/ByteBuffer;", &[]).ok()?.l().ok()?;
        let buf = JByteBuffer::from(obj);
        let ptr = env.get_direct_buffer_address(&buf).ok()?;
        let cap = env.get_direct_buffer_capacity(&buf).ok()?;
        let len = (w as usize) * (h as usize) * 4;
        if ptr.is_null() || cap < len {
            return None;
        }
        let rgba = unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec();
        Some(VideoFrame { width: w as u32, height: h as u32, rgba })
    }
}

/// Открывает URL через `Intent.ACTION_VIEW` (внешние плееры по схемам, браузер).
pub fn open_url(url: &str) -> Result<()> {
    let ctx = ndk_context::android_context();
    let vm = unsafe { JavaVM::from_raw(ctx.vm().cast()) }.map_err(je)?;
    let mut env = vm.attach_current_thread().map_err(je)?;
    let activity = unsafe { JObject::from_raw(ctx.context().cast()) };
    let jurl = env.new_string(url).map_err(je)?;
    let uri_cls = env.find_class("android/net/Uri").map_err(je)?;
    let uri = env
        .call_static_method(uri_cls, "parse", "(Ljava/lang/String;)Landroid/net/Uri;", &[JValue::Object(&jurl)])
        .map_err(je)?
        .l()
        .map_err(je)?;
    let action = env.new_string("android.intent.action.VIEW").map_err(je)?;
    let intent_cls = env.find_class("android/content/Intent").map_err(je)?;
    let intent = env
        .new_object(intent_cls, "(Ljava/lang/String;Landroid/net/Uri;)V", &[JValue::Object(&action), JValue::Object(&uri)])
        .map_err(je)?;
    env.call_method(&intent, "addFlags", "(I)Landroid/content/Intent;", &[JValue::Int(0x1000_0000)]).map_err(je)?;
    env.call_method(&activity, "startActivity", "(Landroid/content/Intent;)V", &[JValue::Object(&intent)]).map_err(je)?;
    Ok(())
}
