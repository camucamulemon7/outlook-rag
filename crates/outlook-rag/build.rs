fn main() {
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        // Match Linux's 8 MiB main-thread stack on Windows MSVC so deep async/DataFusion/COM
        // call stacks never overflow Windows' default 1 MiB main thread stack.
        println!("cargo:rustc-link-arg=/STACK:8388608");
    }
}
