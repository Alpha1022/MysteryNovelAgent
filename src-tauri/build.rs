fn main() {
  // NDK r26 默认只将 ELF 加载段对齐到 4 KiB。APK 的 zipalign 无法改变段对齐。
  // https://developer.android.com/guide/practices/page-sizes
  if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("android")
    && std::env::var("CARGO_CFG_TARGET_POINTER_WIDTH").as_deref() == Ok("64")
  {
    println!("cargo:rustc-link-arg-cdylib=-Wl,-z,max-page-size=16384,-z,common-page-size=16384");
  }
  tauri_build::build()
}
