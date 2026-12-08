//! What nodewise writes for its UI harness (`[ui.registry]` in nodewise.toml): put in this crate as
//! `nodewise_components` when nodewise builds the harness (it sets `NODEWISE_COMPONENTS`); empty otherwise, as only
//! the harness uses it.
fn main() {
    println!("cargo:rerun-if-env-changed=NODEWISE_COMPONENTS");
    let text = match std::env::var("NODEWISE_COMPONENTS") {
        Ok(path) => {
            println!("cargo:rerun-if-changed={path}");
            std::fs::read_to_string(&path).unwrap_or_default()
        }
        // Without nodewise: only what the app's own code calls (the program's start, which does nothing).
        Err(_) => "pub fn start<T>(_: T) {}\n".to_string(),
    };
    let out = std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("nodewise_components.rs");
    std::fs::write(out, text).unwrap();
}
