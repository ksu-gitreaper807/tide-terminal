fn main() {
    println!("cargo:rerun-if-changed=vendor/kitty-cursor");
    if std::env::var_os("CARGO_FEATURE_DESKTOP").is_some() {
        cc::Build::new()
            .file("vendor/kitty-cursor/adapter.c")
            .std("c11")
            .compile("tide_kitty_cursor");
    }
}
