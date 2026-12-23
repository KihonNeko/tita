//! MIDI sur Android : le service MIDI du système (`MidiManager`) trouve et
//! ouvre l'adaptateur branché en USB, puis les octets passent par l'interface
//! native (`libamidi`). Aucune permission n'est demandée à l'utilisateur.
//!
//! `libamidi` n'existe que depuis Android 10 : elle est chargée à la demande.
//! Avant, rien n'est trouvé et l'adaptateur reste en mode clavier, où ses
//! touches Ctrl servent de manipulateur droit.

use super::{Backend, Found, Msg, Port};
use jni::objects::{Global, JObject, JObjectArray, JString, JValue};
use jni::refs::LoaderContext;
use jni::{jni_sig, jni_str, Env};
use jni_min_helper::{android_context, jni_with_env, DynamicProxy};
use std::ffi::{c_void, CStr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

type JniResult<T> = jni::errors::Result<T>;
type Device = Global<JObject<'static>>;

/// `MidiDeviceInfo.TYPE_USB` : ni Bluetooth, ni ports virtuels d'autres
/// applications, à qui nos réglages n'ont pas à être envoyés.
const TYPE_USB: i32 = 1;
/// Attente maximale de l'ouverture. Courte : quitter l'écran attend la fin
/// de ce thread.
const OPEN_TIMEOUT: Duration = Duration::from_millis(1500);
/// Pause entre deux lectures à vide (la lecture d'`AMidi` ne bloque pas).
const IDLE: Duration = Duration::from_millis(1);
/// Erreurs de lecture d'affilée avant de considérer le port comme perdu.
const MAX_ERRORS: u32 = 200;
/// Laisse partir les derniers messages : fermer un port jette ce que le
/// système n'a pas encore écrit vers l'USB.
const FLUSH: Duration = Duration::from_millis(60);
/// Au-delà, l'horodatage du système n'est pas crédible : on date à la réception.
const MAX_AGE: Duration = Duration::from_millis(500);

// ─────────────────────────────── libamidi ───────────────────────────────

const DATA: i32 = 1;

struct Amidi {
    from_java: unsafe extern "C" fn(*mut jni::sys::JNIEnv, jni::sys::jobject, *mut *mut c_void) -> i32,
    release: unsafe extern "C" fn(*mut c_void) -> i32,
    input_open: unsafe extern "C" fn(*const c_void, i32, *mut *mut c_void) -> i32,
    input_close: unsafe extern "C" fn(*const c_void),
    input_send: unsafe extern "C" fn(*const c_void, *const u8, usize) -> isize,
    output_open: unsafe extern "C" fn(*const c_void, i32, *mut *mut c_void) -> i32,
    output_close: unsafe extern "C" fn(*const c_void),
    output_receive: unsafe extern "C" fn(*const c_void, *mut i32, *mut u8, usize, *mut usize, *mut i64) -> isize,
}

/// La bibliothèque, chargée une seule fois. `None` avant Android 10.
fn amidi() -> Option<&'static Amidi> {
    static LIB: OnceLock<Option<Amidi>> = OnceLock::new();
    LIB.get_or_init(|| {
        // Sûr : bibliothèque du système, jamais déchargée ; chaque symbole a
        // la signature de `amidi/AMidi.h`.
        unsafe {
            let lib = libc::dlopen(c"libamidi.so".as_ptr(), libc::RTLD_NOW);
            if lib.is_null() {
                log::info!("midi : pas de libamidi (Android 9 ou plus ancien)");
                return None;
            }
            let sym = |name: &CStr| {
                let p = libc::dlsym(lib, name.as_ptr());
                (!p.is_null()).then_some(p)
            };
            Some(Amidi {
                from_java: std::mem::transmute::<*mut c_void, _>(sym(c"AMidiDevice_fromJava")?),
                release: std::mem::transmute::<*mut c_void, _>(sym(c"AMidiDevice_release")?),
                input_open: std::mem::transmute::<*mut c_void, _>(sym(c"AMidiInputPort_open")?),
                input_close: std::mem::transmute::<*mut c_void, _>(sym(c"AMidiInputPort_close")?),
                input_send: std::mem::transmute::<*mut c_void, _>(sym(c"AMidiInputPort_send")?),
                output_open: std::mem::transmute::<*mut c_void, _>(sym(c"AMidiOutputPort_open")?),
                output_close: std::mem::transmute::<*mut c_void, _>(sym(c"AMidiOutputPort_close")?),
                output_receive: std::mem::transmute::<*mut c_void, _>(sym(c"AMidiOutputPort_receive")?),
            })
        }
    })
    .as_ref()
}

// ───────────────────────────── MidiManager ─────────────────────────────

/// Le service MIDI. Nul sur un appareil qui n'en a pas.
fn manager<'a>(env: &mut Env<'a>) -> JniResult<JObject<'a>> {
    let name = env.new_string("midi")?;
    env.call_method(
        android_context(),
        jni_str!("getSystemService"),
        jni_sig!("(Ljava/lang/String;)Ljava/lang/Object;"),
        &[(&name).into()],
    )?
    .l()
}

fn devices<'a>(env: &mut Env<'a>, manager: &JObject<'a>) -> JniResult<Vec<JObject<'a>>> {
    let list = env
        .call_method(manager, jni_str!("getDevices"), jni_sig!("()[Landroid/media/midi/MidiDeviceInfo;"), &[])?
        .l()?;
    let list = JObjectArray::<JObject>::cast_local(env, list)?;
    (0..list.len(env)?).map(|i| list.get_element(env, i)).collect()
}

fn device_id(env: &mut Env, info: &JObject) -> JniResult<i32> {
    env.call_method(info, jni_str!("getId"), jni_sig!("()I"), &[])?.i()
}

/// Appareil USB qui sait à la fois recevoir et émettre.
fn usable(env: &mut Env, info: &JObject) -> JniResult<bool> {
    let kind = env.call_method(info, jni_str!("getType"), jni_sig!("()I"), &[])?.i()?;
    let inputs = env.call_method(info, jni_str!("getInputPortCount"), jni_sig!("()I"), &[])?.i()?;
    let outputs = env.call_method(info, jni_str!("getOutputPortCount"), jni_sig!("()I"), &[])?.i()?;
    Ok(kind == TYPE_USB && inputs > 0 && outputs > 0)
}

/// Nom du produit. La propriété « name » y ajoute un numéro et « MIDI 1.0 » :
/// elle ne sert que si le produit ne dit pas son nom.
fn device_name(env: &mut Env, info: &JObject) -> JniResult<String> {
    let props = env.call_method(info, jni_str!("getProperties"), jni_sig!("()Landroid/os/Bundle;"), &[])?.l()?;
    for key in ["product", "name"] {
        let key = env.new_string(key)?;
        let value = env
            .call_method(
                &props,
                jni_str!("getString"),
                jni_sig!("(Ljava/lang/String;)Ljava/lang/String;"),
                &[(&key).into()],
            )?
            .l()?;
        if value.is_null() {
            continue;
        }
        let value = JString::cast_local(env, value)?.to_string();
        if !value.trim().is_empty() {
            return Ok(value.trim().to_string());
        }
    }
    Ok("USB MIDI".into())
}

/// Ouvre l'appareil `id`. Le système répond par un rappel, dans un autre thread.
fn open_device(id: &str) -> JniResult<Option<Device>> {
    let (tx, rx) = mpsc::channel::<Option<Device>>();
    let listener = jni_with_env(|env| {
        let manager = manager(env)?;
        let mut wanted = None;
        for info in devices(env, &manager)? {
            if device_id(env, &info)?.to_string() == id {
                wanted = Some(info);
            }
        }
        let Some(info) = wanted else { return Ok(None) };
        let listener = DynamicProxy::build(
            env,
            &LoaderContext::None,
            &[jni_str!("android/media/midi/MidiManager$OnDeviceOpenedListener")],
            move |env, method, args| {
                if method.get_name(env)?.to_string() == "onDeviceOpened" {
                    let device = args.get_element(env, 0)?;
                    let device = if device.is_null() { None } else { Some(env.new_global_ref(&device)?) };
                    // Plus personne n'attend : ne pas garder l'appareil ouvert.
                    if let Err(mpsc::SendError(Some(late))) = tx.send(device) {
                        close_device(env, &late);
                    }
                }
                Ok(JObject::null())
            },
        )?;
        env.call_method(
            &manager,
            jni_str!("openDevice"),
            jni_sig!("(Landroid/media/midi/MidiDeviceInfo;Landroid/media/midi/MidiManager$OnDeviceOpenedListener;Landroid/os/Handler;)V"),
            &[(&info).into(), JValue::Object(listener.as_ref()), JValue::Object(&JObject::null())],
        )?;
        Ok(Some(listener))
    })?;
    // `listener` doit vivre jusqu'au rappel : le lâcher l'annule.
    let Some(_listener) = listener else { return Ok(None) };
    Ok(rx.recv_timeout(OPEN_TIMEOUT).ok().flatten())
}

fn close_device(env: &mut Env, device: &Device) {
    let _ = env.call_method(device.as_obj(), jni_str!("close"), jni_sig!("()V"), &[]);
    // Une erreur à la fermeture ne change rien : ne pas la laisser en attente.
    if env.exception_check() {
        env.exception_clear();
    }
}

// ─────────────────────────────── Backend ───────────────────────────────

pub struct Android;

pub fn backend() -> Android {
    Android
}

impl Backend for Android {
    type Port = AndroidPort;

    fn scan(&mut self) -> Vec<Found> {
        if amidi().is_none() {
            return Vec::new();
        }
        let found = jni_with_env(|env| {
            let manager = manager(env)?;
            if manager.is_null() {
                return Ok(Vec::new());
            }
            let mut found = Vec::new();
            for info in devices(env, &manager)? {
                if usable(env, &info)? {
                    found.push(Found { id: device_id(env, &info)?.to_string(), name: device_name(env, &info)? });
                }
            }
            Ok(found)
        });
        found.unwrap_or_else(|e| {
            log::warn!("midi : recherche impossible : {e}");
            Vec::new()
        })
    }

    fn open(&mut self, found: &Found, tx: Sender<Msg>) -> Option<AndroidPort> {
        let api = amidi()?;
        let device = match open_device(&found.id) {
            Ok(Some(device)) => device,
            Ok(None) => {
                log::warn!("midi : {} ne s'ouvre pas", found.name);
                return None;
            }
            Err(e) => {
                log::warn!("midi : {} : {e}", found.name);
                return None;
            }
        };
        // Construit tout de suite : sa destruction referme ce qui est ouvert,
        // quelle que soit l'étape qui échoue ensuite.
        let mut port = AndroidPort {
            api,
            device,
            native: std::ptr::null_mut(),
            input: std::ptr::null_mut(),
            output: std::ptr::null_mut(),
            sent: false,
            stop: Arc::new(AtomicBool::new(false)),
            reader: None,
        };
        let native = jni_with_env(|env| {
            let mut native = std::ptr::null_mut();
            // Sûr : `device` est un `MidiDevice` ouvert, `env` est celui de ce thread.
            let status = unsafe { (api.from_java)(env.get_raw(), port.device.as_obj().as_raw(), &mut native) };
            Ok(if status == 0 { native } else { std::ptr::null_mut() })
        });
        port.native = native.unwrap_or(std::ptr::null_mut());
        if port.native.is_null() {
            log::warn!("midi : {} : pas d'accès natif", found.name);
            return None;
        }
        // Sûr : `native` vient d'être obtenu ; les ports sont fermés avant lui.
        // La sortie de l'appareil d'abord : sa réponse suit notre premier message.
        let opened = unsafe {
            (api.output_open)(port.native, 0, &mut port.output) == 0
                && !port.output.is_null()
                && (api.input_open)(port.native, 0, &mut port.input) == 0
                && !port.input.is_null()
        };
        if !opened {
            log::warn!("midi : {} : port occupé", found.name);
            return None;
        }
        let (output, stop, id) = (port.output as usize, port.stop.clone(), found.id.clone());
        port.reader = Some(thread::spawn(move || read(api, output, &stop, &id, &tx)));
        log::info!("midi : {} ouvert", found.name);
        Some(port)
    }
}

/// Lit la sortie de l'appareil jusqu'à l'arrêt demandé ou la perte du port.
fn read(api: &Amidi, output: usize, stop: &AtomicBool, id: &str, tx: &Sender<Msg>) {
    let output = output as *const c_void;
    let mut buf = [0u8; 256];
    let mut errors = 0;
    while !stop.load(Ordering::Relaxed) {
        let (mut opcode, mut len, mut stamp) = (0i32, 0usize, 0i64);
        // Sûr : le port reste ouvert tant que ce thread n'est pas terminé.
        let n = unsafe { (api.output_receive)(output, &mut opcode, buf.as_mut_ptr(), buf.len(), &mut len, &mut stamp) };
        if n < 0 {
            errors += 1;
            if errors >= MAX_ERRORS {
                let _ = tx.send(Msg::Lost(id.to_string()));
                return;
            }
        } else if n > 0 {
            errors = 0;
            if opcode == DATA && len > 0 {
                let bytes = buf[..len.min(buf.len())].to_vec();
                if tx.send(Msg::Data { id: id.to_string(), at: received_at(stamp), bytes }).is_err() {
                    return;
                }
            }
            continue;
        }
        thread::sleep(IDLE);
    }
}

/// Instant de réception par le système (`System.nanoTime`, la même horloge
/// que `Instant`) : le rythme mesuré ne dépend pas de notre propre retard.
fn received_at(stamp: i64) -> Instant {
    let now = Instant::now();
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // Sûr : `ts` est une structure valide de la pile.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } != 0 {
        return now;
    }
    let clock = ts.tv_sec as i64 * 1_000_000_000 + ts.tv_nsec as i64;
    super::backdate(now, clock, stamp, MAX_AGE)
}

pub struct AndroidPort {
    api: &'static Amidi,
    device: Device,
    native: *mut c_void,
    /// Entrée de l'appareil : là où nous écrivons.
    input: *mut c_void,
    /// Sortie de l'appareil : là où nous lisons.
    output: *mut c_void,
    /// Quelque chose a été écrit : laisser le temps de partir avant de fermer.
    sent: bool,
    stop: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
}

impl Port for AndroidPort {
    fn send(&mut self, bytes: &[u8]) -> bool {
        self.sent = true;
        // Sûr : le port est ouvert (sinon `open` n'a rien renvoyé).
        let n = unsafe { (self.api.input_send)(self.input, bytes.as_ptr(), bytes.len()) };
        n == bytes.len() as isize
    }
}

impl Drop for AndroidPort {
    fn drop(&mut self) {
        if self.sent {
            thread::sleep(FLUSH);
        }
        self.stop.store(true, Ordering::Relaxed);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        // Sûr : plus aucun thread ne se sert des ports ; chacun est fermé une
        // seule fois, avant l'appareil dont il dépend.
        unsafe {
            if !self.input.is_null() {
                (self.api.input_close)(self.input);
            }
            if !self.output.is_null() {
                (self.api.output_close)(self.output);
            }
            if !self.native.is_null() {
                (self.api.release)(self.native);
            }
        }
        let _ = jni_with_env(|env| {
            close_device(env, &self.device);
            Ok(())
        });
    }
}
