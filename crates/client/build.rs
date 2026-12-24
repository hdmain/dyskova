//! WinFsp is not in the search path of Windows. Loading its DLL only when it is
//! used lets the program find it first, and work without it for other commands.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let var = |name: &str| std::env::var(name).unwrap_or_default();
    if var("CARGO_CFG_TARGET_OS") == "windows" && var("CARGO_CFG_TARGET_ENV") == "msvc" {
        let dll = if var("CARGO_CFG_TARGET_ARCH") == "aarch64" { "a64" } else { "x64" };
        println!("cargo:rustc-link-lib=dylib=delayimp");
        println!("cargo:rustc-link-arg=/DELAYLOAD:winfsp-{dll}.dll");
    }
}
