//! Android asks the user before any app can use the microphone (runtime permission).
use jni::objects::{JObject, JValue};
use winit::platform::android::activity::AndroidApp;
use jni::{jni_sig, jni_str, JavaVM};

/// True if the permission is already allowed; otherwise shows Android's prompt and returns false.
/// The ndk_context object is the Application, which can't show prompts: that needs the Activity,
/// on the Java UI thread.
pub fn ensure_perm(app: &AndroidApp, name: &'static str) -> bool {
    let granted = with_env(|env| {
        let ctx = unsafe { JObject::from_raw(env, ndk_context::android_context().context().cast()) };
        let perm = env.new_string(name)?;
        Ok(env.call_method(&ctx, jni_str!("checkSelfPermission"), jni_sig!("(Ljava/lang/String;)I"), &[JValue::Object(&perm)])?.i()? == 0)
    });
    match granted {
        Ok(true) => return true,
        Ok(false) => {}
        Err(e) => log::error!("{name} check: {e}"),
    }
    let activity = app.activity_as_ptr() as usize;
    app.run_on_java_main_thread(Box::new(move || {
        let r = with_env(|env| {
            let activity = unsafe { JObject::from_raw(env, activity as jni::sys::jobject) };
            let perm = env.new_string(name)?;
            let arr = env.new_object_array(1, jni_str!("java/lang/String"), &perm)?;
            env.call_method(&activity, jni_str!("requestPermissions"), jni_sig!("([Ljava/lang/String;I)V"), &[JValue::Object(&arr), JValue::Int(1)])?;
            Ok(())
        });
        if let Err(e) = r {
            log::error!("{name} prompt: {e}");
        }
    }));
    false
}

fn with_env<T>(f: impl FnOnce(&mut jni::Env) -> Result<T, jni::errors::Error>) -> Result<T, jni::errors::Error> {
    let vm = unsafe { JavaVM::from_raw(ndk_context::android_context().vm().cast()) };
    vm.attach_current_thread(f)
}

/// Opens a web link in the phone's browser (Android Intent.ACTION_VIEW). Err = why it failed.
pub fn open_url(url: &str) -> Result<(), String> {
    let ctx = ndk_context::android_context();
    let vm = unsafe { JavaVM::from_raw(ctx.vm().cast()) };
    let r: Result<(), jni::errors::Error> = vm.attach_current_thread(|env| {
        let activity = unsafe { JObject::from_raw(env, ctx.context().cast()) };
        let jurl = env.new_string(url)?;
        let uri = env.call_static_method(jni_str!("android/net/Uri"), jni_str!("parse"), jni_sig!("(Ljava/lang/String;)Landroid/net/Uri;"), &[JValue::Object(&jurl)])?.l()?;
        let action = env.new_string("android.intent.action.VIEW")?;
        let intent = env.new_object(jni_str!("android/content/Intent"), jni_sig!("(Ljava/lang/String;Landroid/net/Uri;)V"), &[JValue::Object(&action), JValue::Object(&uri)])?;
        // FLAG_ACTIVITY_NEW_TASK: required when Android doesn't treat the caller as an activity.
        env.call_method(&intent, jni_str!("addFlags"), jni_sig!("(I)Landroid/content/Intent;"), &[JValue::Int(0x1000_0000)])?;
        env.call_method(&activity, jni_str!("startActivity"), jni_sig!("(Landroid/content/Intent;)V"), &[JValue::Object(&intent)])?;
        Ok(())
    });
    r.map_err(|e| {
        log::error!("open url: {e}");
        e.to_string()
    })
}

/// Downloads the APK with Android's download manager (shows its own progress notification), then
/// opens the installer. `report` gets status lines for the UI. Err = couldn't even start.
pub fn download_and_install(url: &str, file: &str, report: impl Fn(String) + Send + 'static) -> Result<(), String> {
    let ctx = ndk_context::android_context();
    let vm = unsafe { JavaVM::from_raw(ctx.vm().cast()) };
    let id: Result<i64, jni::errors::Error> = vm.attach_current_thread(|env| {
        let activity = unsafe { JObject::from_raw(env, ctx.context().cast()) };
        let svc = env.new_string("download")?;
        let dm = env.call_method(&activity, jni_str!("getSystemService"), jni_sig!("(Ljava/lang/String;)Ljava/lang/Object;"), &[JValue::Object(&svc)])?.l()?;
        let jurl = env.new_string(url)?;
        let uri = env.call_static_method(jni_str!("android/net/Uri"), jni_str!("parse"), jni_sig!("(Ljava/lang/String;)Landroid/net/Uri;"), &[JValue::Object(&jurl)])?.l()?;
        let req = env.new_object(jni_str!("android/app/DownloadManager$Request"), jni_sig!("(Landroid/net/Uri;)V"), &[JValue::Object(&uri)])?;
        let title = env.new_string("Kinlink update")?;
        env.call_method(&req, jni_str!("setTitle"), jni_sig!("(Ljava/lang/CharSequence;)Landroid/app/DownloadManager$Request;"), &[JValue::Object(&title)])?;
        let mime = env.new_string("application/vnd.android.package-archive")?;
        env.call_method(&req, jni_str!("setMimeType"), jni_sig!("(Ljava/lang/String;)Landroid/app/DownloadManager$Request;"), &[JValue::Object(&mime)])?;
        // VISIBILITY_VISIBLE_NOTIFY_COMPLETED: tapping the finished notification also installs.
        env.call_method(&req, jni_str!("setNotificationVisibility"), jni_sig!("(I)Landroid/app/DownloadManager$Request;"), &[JValue::Int(1)])?;
        let (dir, name) = (env.new_string("Download")?, env.new_string(file)?);
        env.call_method(&req, jni_str!("setDestinationInExternalPublicDir"), jni_sig!("(Ljava/lang/String;Ljava/lang/String;)Landroid/app/DownloadManager$Request;"), &[JValue::Object(&dir), JValue::Object(&name)])?;
        env.call_method(&dm, jni_str!("enqueue"), jni_sig!("(Landroid/app/DownloadManager$Request;)J"), &[JValue::Object(&req)])?.j()
    });
    let id = id.map_err(|e| {
        log::error!("download: {e}");
        e.to_string()
    })?;
    std::thread::spawn(move || {
        // getUriForDownloadedFile stays null until the download has finished successfully.
        for _ in 0..1200 {
            std::thread::sleep(std::time::Duration::from_millis(500));
            let ctx = ndk_context::android_context();
            let vm = unsafe { JavaVM::from_raw(ctx.vm().cast()) };
            let done: Result<bool, jni::errors::Error> = vm.attach_current_thread(|env| {
                let activity = unsafe { JObject::from_raw(env, ctx.context().cast()) };
                let svc = env.new_string("download")?;
                let dm = env.call_method(&activity, jni_str!("getSystemService"), jni_sig!("(Ljava/lang/String;)Ljava/lang/Object;"), &[JValue::Object(&svc)])?.l()?;
                let uri = env.call_method(&dm, jni_str!("getUriForDownloadedFile"), jni_sig!("(J)Landroid/net/Uri;"), &[JValue::Long(id)])?.l()?;
                if uri.is_null() {
                    return Ok(false);
                }
                let action = env.new_string("android.intent.action.VIEW")?;
                let intent = env.new_object(jni_str!("android/content/Intent"), jni_sig!("(Ljava/lang/String;)V"), &[JValue::Object(&action)])?;
                let mime = env.new_string("application/vnd.android.package-archive")?;
                env.call_method(&intent, jni_str!("setDataAndType"), jni_sig!("(Landroid/net/Uri;Ljava/lang/String;)Landroid/content/Intent;"), &[JValue::Object(&uri), JValue::Object(&mime)])?;
                // NEW_TASK | GRANT_READ_URI_PERMISSION
                env.call_method(&intent, jni_str!("addFlags"), jni_sig!("(I)Landroid/content/Intent;"), &[JValue::Int(0x1000_0001)])?;
                env.call_method(&activity, jni_str!("startActivity"), jni_sig!("(Landroid/content/Intent;)V"), &[JValue::Object(&intent)])?;
                Ok(true)
            });
            match done {
                Ok(true) => return report(String::new()),
                Ok(false) => {}
                Err(e) => {
                    log::error!("install: {e}");
                    return report(format!("Downloaded. Open the notification or your Downloads folder to install it. ({e})"));
                }
            }
        }
        report("The download didn't finish. Check the notification.".into());
    });
    Ok(())
}


/// Window.addFlags/clearFlags on the activity (`activity` = AndroidApp::activity_as_ptr). Must run on
/// the Java UI thread. android-activity's own set_window_flags deadlocks against its event loop.
pub fn window_flags(activity: usize, add: i32, clear: i32) {
    let ctx = ndk_context::android_context();
    let vm = unsafe { JavaVM::from_raw(ctx.vm().cast()) };
    let r: Result<(), jni::errors::Error> = vm.attach_current_thread(|env| {
        let activity = unsafe { JObject::from_raw(env, activity as jni::sys::jobject) };
        let window = env.call_method(&activity, jni_str!("getWindow"), jni_sig!("()Landroid/view/Window;"), &[])?.l()?;
        env.call_method(&window, jni_str!("clearFlags"), jni_sig!("(I)V"), &[JValue::Int(clear)])?;
        env.call_method(&window, jni_str!("addFlags"), jni_sig!("(I)V"), &[JValue::Int(add)])?;
        Ok(())
    });
    if let Err(e) = r {
        log::error!("window flags: {e}");
    }
}

/// Asks for notification permission (Android 13+; older versions allow them by default).
pub fn ask_notifications(app: &AndroidApp) {
    let sdk = with_env(|env| env.get_static_field(jni_str!("android/os/Build$VERSION"), jni_str!("SDK_INT"), jni_sig!("I"))?.i());
    if sdk.is_ok_and(|v| v >= 33) {
        ensure_perm(app, "android.permission.POST_NOTIFICATIONS");
    }
}

/// Shows an Android notification; tapping it opens Kinlink.
pub fn notify(id: i32, title: &str, text: &str) {
    let ctx = ndk_context::android_context();
    let vm = unsafe { JavaVM::from_raw(ctx.vm().cast()) };
    let r: Result<(), jni::errors::Error> = vm.attach_current_thread(|env| {
        let app = unsafe { JObject::from_raw(env, ctx.context().cast()) };
        let svc = env.new_string("notification")?;
        let nm = env.call_method(&app, jni_str!("getSystemService"), jni_sig!("(Ljava/lang/String;)Ljava/lang/Object;"), &[JValue::Object(&svc)])?.l()?;
        let chan_id = env.new_string("kinlink")?;
        let chan_name = env.new_string("Kinlink")?;
        // IMPORTANCE_DEFAULT = 3
        let chan = env.new_object(jni_str!("android/app/NotificationChannel"), jni_sig!("(Ljava/lang/String;Ljava/lang/CharSequence;I)V"), &[JValue::Object(&chan_id), JValue::Object(&chan_name), JValue::Int(3)])?;
        env.call_method(&nm, jni_str!("createNotificationChannel"), jni_sig!("(Landroid/app/NotificationChannel;)V"), &[JValue::Object(&chan)])?;
        let info = env.call_method(&app, jni_str!("getApplicationInfo"), jni_sig!("()Landroid/content/pm/ApplicationInfo;"), &[])?.l()?;
        let icon = env.get_field(&info, jni_str!("icon"), jni_sig!("I"))?.i()?;
        let b = env.new_object(jni_str!("android/app/Notification$Builder"), jni_sig!("(Landroid/content/Context;Ljava/lang/String;)V"), &[JValue::Object(&app), JValue::Object(&chan_id)])?;
        let (jt, jx) = (env.new_string(title)?, env.new_string(text)?);
        env.call_method(&b, jni_str!("setSmallIcon"), jni_sig!("(I)Landroid/app/Notification$Builder;"), &[JValue::Int(icon)])?;
        env.call_method(&b, jni_str!("setContentTitle"), jni_sig!("(Ljava/lang/CharSequence;)Landroid/app/Notification$Builder;"), &[JValue::Object(&jt)])?;
        env.call_method(&b, jni_str!("setContentText"), jni_sig!("(Ljava/lang/CharSequence;)Landroid/app/Notification$Builder;"), &[JValue::Object(&jx)])?;
        env.call_method(&b, jni_str!("setAutoCancel"), jni_sig!("(Z)Landroid/app/Notification$Builder;"), &[JValue::Bool(true)])?;
        // Tap: open Kinlink (FLAG_IMMUTABLE).
        let pm = env.call_method(&app, jni_str!("getPackageManager"), jni_sig!("()Landroid/content/pm/PackageManager;"), &[])?.l()?;
        let pkg = env.call_method(&app, jni_str!("getPackageName"), jni_sig!("()Ljava/lang/String;"), &[])?.l()?;
        let launch = env.call_method(&pm, jni_str!("getLaunchIntentForPackage"), jni_sig!("(Ljava/lang/String;)Landroid/content/Intent;"), &[JValue::Object(&pkg)])?.l()?;
        if !launch.is_null() {
            let pi = env.call_static_method(jni_str!("android/app/PendingIntent"), jni_str!("getActivity"), jni_sig!("(Landroid/content/Context;ILandroid/content/Intent;I)Landroid/app/PendingIntent;"), &[JValue::Object(&app), JValue::Int(0), JValue::Object(&launch), JValue::Int(0x0400_0000)])?.l()?;
            env.call_method(&b, jni_str!("setContentIntent"), jni_sig!("(Landroid/app/PendingIntent;)Landroid/app/Notification$Builder;"), &[JValue::Object(&pi)])?;
        }
        let n = env.call_method(&b, jni_str!("build"), jni_sig!("()Landroid/app/Notification;"), &[])?.l()?;
        env.call_method(&nm, jni_str!("notify"), jni_sig!("(ILandroid/app/Notification;)V"), &[JValue::Int(id), JValue::Object(&n)])?;
        Ok(())
    });
    if let Err(e) = r {
        log::error!("notification: {e}");
    }
}
