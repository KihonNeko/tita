//! Ce qu'Android fait à la place de `curl` et du remplacement d'exécutable :
//! la question à GitHub passe par la pile réseau du système, et la mise à
//! jour est remise au navigateur, qui télécharge l'APK ; l'utilisateur
//! l'ouvre, et Android installe par-dessus l'application en place.
//!
//! Tout passe par JNI sur des classes du système : l'application n'embarque
//! aucun code Java. Une exception Java revient comme une erreur, jamais
//! comme un plantage.

use jni::objects::{JObject, JValue};
use jni::{jni_sig, jni_str, JavaVM};
use tita::update::{Error, Platform, Release};

/// Taille maximale acceptée pour la réponse de GitHub.
const MAX_BODY: usize = 1 << 20;
/// `Intent.FLAG_ACTIVITY_NEW_TASK`.
const NEW_TASK: i32 = 0x1000_0000;

/// La mise à jour telle qu'elle se fait sur Android.
pub fn platform() -> Platform {
    Platform { asset_suffix: "android.apk", fetch, install }
}

fn vm() -> JavaVM {
    // Renseigné par android-activity avant `android_main`.
    unsafe { JavaVM::from_raw(ndk_context::android_context().vm().cast()) }
}

/// `GET url` avec `java.net.HttpURLConnection`. À appeler hors du thread
/// principal : Android interdit le réseau sur celui-ci.
fn fetch(url: &str) -> Result<String, Error> {
    let body = vm().attach_current_thread(|env| -> jni::errors::Result<Vec<u8>> {
        let address = env.new_string(url)?;
        let url = env.new_object(jni_str!("java/net/URL"), jni_sig!("(Ljava/lang/String;)V"), &[(&address).into()])?;
        let conn = env
            .call_method(&url, jni_str!("openConnection"), jni_sig!("()Ljava/net/URLConnection;"), &[])?
            .l()?;
        env.call_method(&conn, jni_str!("setConnectTimeout"), jni_sig!("(I)V"), &[JValue::Int(10_000)])?;
        env.call_method(&conn, jni_str!("setReadTimeout"), jni_sig!("(I)V"), &[JValue::Int(10_000)])?;
        let (name, value) = (env.new_string("Accept")?, env.new_string("application/vnd.github+json")?);
        env.call_method(
            &conn,
            jni_str!("setRequestProperty"),
            jni_sig!("(Ljava/lang/String;Ljava/lang/String;)V"),
            &[(&name).into(), (&value).into()],
        )?;
        // Lève une exception si le serveur répond par une erreur.
        let stream = env
            .call_method(&conn, jni_str!("getInputStream"), jni_sig!("()Ljava/io/InputStream;"), &[])?
            .l()?;
        let buffer = env.new_byte_array(8192)?;
        let mut body = Vec::new();
        loop {
            let n = env.call_method(&stream, jni_str!("read"), jni_sig!("([B)I"), &[(&buffer).into()])?.i()?;
            if n < 0 || body.len() > MAX_BODY {
                break;
            }
            let mut chunk = vec![0i8; n as usize];
            buffer.get_region(env, 0, &mut chunk)?;
            body.extend(chunk.iter().map(|b| *b as u8));
        }
        env.call_method(&stream, jni_str!("close"), jni_sig!("()V"), &[])?;
        Ok(body)
    });
    match body {
        Ok(bytes) if bytes.len() <= MAX_BODY => Ok(String::from_utf8_lossy(&bytes).into_owned()),
        Ok(_) => Err(Error::Network),
        Err(e) => {
            log::warn!("mise à jour : {e}");
            Err(Error::Network)
        }
    }
}

/// Ouvre l'adresse de l'APK dans le navigateur (`Intent.ACTION_VIEW`).
fn install(release: &Release) -> Result<(), Error> {
    let opened = vm().attach_current_thread(|env| -> jni::errors::Result<()> {
        // L'activité : une référence globale tenue par android-activity.
        let activity = unsafe { JObject::from_raw(env, ndk_context::android_context().context().cast()) };
        let address = env.new_string(&release.url)?;
        let uri = env
            .call_static_method(
                jni_str!("android/net/Uri"),
                jni_str!("parse"),
                jni_sig!("(Ljava/lang/String;)Landroid/net/Uri;"),
                &[(&address).into()],
            )?
            .l()?;
        let action = env.new_string("android.intent.action.VIEW")?;
        let intent = env.new_object(
            jni_str!("android/content/Intent"),
            jni_sig!("(Ljava/lang/String;Landroid/net/Uri;)V"),
            &[(&action).into(), (&uri).into()],
        )?;
        env.call_method(
            &intent,
            jni_str!("addFlags"),
            jni_sig!("(I)Landroid/content/Intent;"),
            &[JValue::Int(NEW_TASK)],
        )?;
        env.call_method(
            &activity,
            jni_str!("startActivity"),
            jni_sig!("(Landroid/content/Intent;)V"),
            &[(&intent).into()],
        )?;
        Ok(())
    });
    opened.map_err(|e| {
        log::warn!("mise à jour : {e}");
        Error::Handoff
    })
}
