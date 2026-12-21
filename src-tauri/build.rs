fn main() {
    println!(
        "cargo:rustc-env=FSS_TARGET={}",
        std::env::var("TARGET").unwrap()
    );
    #[cfg(feature = "desktop")]
    tauri_build::build();
    #[cfg(feature = "cluster-rpc")]
    compile_compute_proto();
}

#[cfg(feature = "cluster-rpc")]
fn compile_compute_proto() {
    let proto_path = "proto/compute.proto";
    println!("cargo:rerun-if-changed={proto_path}");
    let protoc = protoc_bin_vendored::protoc_bin_path()
        .expect("vendored protoc binary must be available for cluster-rpc");
    let mut config = tonic_prost_build::Config::new();
    config.protoc_executable(protoc);
    tonic_prost_build::configure()
        .build_server(true)
        .build_client(true)
        .compile_with_config(config, &[proto_path], &["proto"])
        .expect("failed to compile proto/compute.proto");
}
