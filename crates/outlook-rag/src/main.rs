//! Lightweight binary entrypoint for `outlook-rag`.

fn main() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(8 * 1024 * 1024)
        .build()
        .expect("failed to initialize Tokio runtime");
    let code = runtime.block_on(outlook_rag::cli::run());
    std::process::exit(code);
}
