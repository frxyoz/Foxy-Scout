fn main() {
    println!(
        "cargo:rustc-env=FSS_TARGET={}",
        std::env::var("TARGET").unwrap()
    );
    #[cfg(feature = "desktop")]
    tauri_build::build()
}
