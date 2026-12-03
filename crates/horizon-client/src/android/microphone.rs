//! The microphone permission voice chat needs (`RECORD_AUDIO`), asked for the
//! first time voice chat wants the microphone, never before.
use jni::objects::{JObject, JValue};

const PERMISSION: &str = "android.permission.RECORD_AUDIO";
/// `requestPermissions`' request code; the answer is read back with `granted`.
const REQUEST: i32 = 203;

/// Whether the player allowed the microphone.
pub fn granted() -> bool {
    crate::platform::with_context(|env, activity| {
        let name = JObject::from(env.new_string(PERMISSION)?);
        Ok(env
            .call_method(
                activity,
                "checkSelfPermission",
                "(Ljava/lang/String;)I",
                &[JValue::Object(&name)],
            )?
            .i()?
            == 0)
    })
    .unwrap_or(false)
}

/// Shows Android's permission dialog.
pub fn request() {
    let _ = crate::platform::with_context(|env, activity| {
        let permissions = env.new_object_array(1, "java/lang/String", JObject::null())?;
        env.set_object_array_element(&permissions, 0, env.new_string(PERMISSION)?)?;
        env.call_method(
            activity,
            "requestPermissions",
            "([Ljava/lang/String;I)V",
            &[JValue::Object(permissions.as_ref()), JValue::Int(REQUEST)],
        )?;
        Ok(())
    });
}
