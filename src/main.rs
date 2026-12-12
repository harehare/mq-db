//! mq-db CLI – Markdown-specialised embedded database command-line tool.

mod cli;
mod commands;
mod open;
mod render;
mod repl;
mod serve;

#[cfg(feature = "use_mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// Planning and evaluating SQL recurse once per level of nesting; the default
/// 2 MiB is not enough for the longest statement the parser accepts.
const THREAD_STACK_SIZE: usize = 16 << 20;

fn main() -> anyhow::Result<()> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(THREAD_STACK_SIZE)
        .build()?
        .block_on(cli::run())
}
