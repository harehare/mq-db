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

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    cli::run().await
}
