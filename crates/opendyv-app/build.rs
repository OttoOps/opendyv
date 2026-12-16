fn main() {
    println!("cargo::rerun-if-changed=opendyv.manifest");
    if std::env::var("TARGET").is_ok_and(|target| target.ends_with("-windows-msvc")) {
        let root = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        println!("cargo::rustc-link-arg-bin=opendyv=/MANIFEST:EMBED");
        println!("cargo::rustc-link-arg-bin=opendyv=/MANIFESTINPUT:{root}/opendyv.manifest");
    }
}
