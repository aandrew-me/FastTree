fn main() {
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        println!("cargo:rerun-if-changed=assets/fasttree.rc");
        println!("cargo:rerun-if-changed=assets/fasttree.ico");
        embed_resource::compile("assets/fasttree.rc", embed_resource::NONE)
            .manifest_required()
            .expect("failed to embed the FastTree icon");
    }

    // MSVC emits a PDB by default even when Rust debug information is disabled.
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
        && std::env::var("DEBUG").as_deref() == Ok("false")
    {
        println!("cargo:rustc-link-arg=/DEBUG:NONE");
    }
}
