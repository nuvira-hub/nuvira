fn main() -> std::io::Result<()> {
    let files = ["../../proto/nuvira/v1/session.proto", "../../proto/nuvira/v1/rendezvous.proto"];

    // SAFETY: build scripts are single-threaded, nobody reads the environment concurrently.
    unsafe {
        std::env::set_var(
            "PROTOC",
            protoc_bin_vendored::protoc_bin_path().expect("bundled protoc not available"),
        );
    }
    for file in files {
        println!("cargo:rerun-if-changed={file}");
    }
    prost_build::Config::new()
        // A saved credential (S6) carries a password: its Debug is written by hand
        // in lib.rs and never shows the user name nor the password.
        .skip_debug(["nuvira.v1.Credential"])
        .compile_protos(&files, &["../../proto"])
}
