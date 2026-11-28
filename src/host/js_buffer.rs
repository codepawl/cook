use std::mem::size_of;
use std::ptr;

use napi::bindgen_prelude::{
    Float32Array, FromNapiValue, Result, ToNapiValue, TypeName, Uint8Array, ValidateNapiValue, ValueType,
};
use napi::{sys, Error, Status};

/// `Vec<f32>` returned to JavaScript as a V8-owned `Float32Array`.
///
/// Using `napi::bindgen_prelude::Float32Array::new(Vec<f32>)` backs the JS view with an external buffer whose
/// Rust drop waits on a libuv macrotask finalizer, retaining tens of MB per frame in synchronous or promise loops (#34).
/// Copying into `napi_create_arraybuffer` drops the Rust `Vec` immediately and lets V8's GC reclaim the memory anywhere.
pub struct OwnedFloat32Array(pub Vec<f32>);

/// `Vec<u8>` returned to JavaScript as a V8-owned `Uint8Array` (same immediate-drop behavior as `OwnedFloat32Array`).
pub struct OwnedUint8Array(pub Vec<u8>);

unsafe fn to_owned_typed_array(
    env: sys::napi_env,
    bytes: &[u8],
    element_count: usize,
    array_type: sys::napi_typedarray_type,
) -> Result<sys::napi_value> {
    let mut arraybuffer_value = ptr::null_mut();
    let mut underlying_data = ptr::null_mut();
    let buffer_status =
        unsafe { sys::napi_create_arraybuffer(env, bytes.len(), &mut underlying_data, &mut arraybuffer_value) };
    if buffer_status != sys::Status::napi_ok {
        return Err(Error::new(
            Status::from(buffer_status),
            "Failed to create V8-owned ArrayBuffer".to_owned(),
        ));
    }
    if !bytes.is_empty() {
        unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), underlying_data.cast(), bytes.len()) };
    }
    let mut typedarray_value = ptr::null_mut();
    let view_status = unsafe {
        sys::napi_create_typedarray(
            env,
            array_type,
            element_count,
            arraybuffer_value,
            0,
            &mut typedarray_value,
        )
    };
    if view_status != sys::Status::napi_ok {
        return Err(Error::new(
            Status::from(view_status),
            "Failed to create TypedArray view".to_owned(),
        ));
    }
    Ok(typedarray_value)
}

impl TypeName for OwnedFloat32Array {
    fn type_name() -> &'static str {
        "TypedArray<f32>"
    }

    fn value_type() -> ValueType {
        ValueType::Object
    }
}

impl ValidateNapiValue for OwnedFloat32Array {
    unsafe fn validate(env: sys::napi_env, napi_val: sys::napi_value) -> Result<sys::napi_value> {
        unsafe { Float32Array::validate(env, napi_val) }
    }
}

impl FromNapiValue for OwnedFloat32Array {
    unsafe fn from_napi_value(env: sys::napi_env, napi_val: sys::napi_value) -> Result<Self> {
        let view = unsafe { Float32Array::from_napi_value(env, napi_val)? };
        Ok(Self(view.to_vec()))
    }
}

impl ToNapiValue for OwnedFloat32Array {
    unsafe fn to_napi_value(env: sys::napi_env, value: Self) -> Result<sys::napi_value> {
        let length = value.0.len();
        let byte_length = length
            .checked_mul(size_of::<f32>())
            .ok_or_else(|| Error::new(Status::InvalidArg, "OwnedFloat32Array byte length overflows usize".to_owned()))?;
        let bytes = unsafe { std::slice::from_raw_parts(value.0.as_ptr().cast::<u8>(), byte_length) };
        unsafe { to_owned_typed_array(env, bytes, length, sys::TypedarrayType::float32_array) }
    }
}

impl TypeName for OwnedUint8Array {
    fn type_name() -> &'static str {
        "TypedArray<u8>"
    }

    fn value_type() -> ValueType {
        ValueType::Object
    }
}

impl ValidateNapiValue for OwnedUint8Array {
    unsafe fn validate(env: sys::napi_env, napi_val: sys::napi_value) -> Result<sys::napi_value> {
        unsafe { Uint8Array::validate(env, napi_val) }
    }
}

impl FromNapiValue for OwnedUint8Array {
    unsafe fn from_napi_value(env: sys::napi_env, napi_val: sys::napi_value) -> Result<Self> {
        let view = unsafe { Uint8Array::from_napi_value(env, napi_val)? };
        Ok(Self(view.to_vec()))
    }
}

impl ToNapiValue for OwnedUint8Array {
    unsafe fn to_napi_value(env: sys::napi_env, value: Self) -> Result<sys::napi_value> {
        unsafe { to_owned_typed_array(env, &value.0, value.0.len(), sys::TypedarrayType::uint8_array) }
    }
}
