//! One function per subcommand; `run` picks the one the user asked for.

mod backup;
mod index;
mod keys;
mod maintenance;
mod query;

use crate::cli::Commands;

pub(crate) async fn run(command: Commands) -> anyhow::Result<()> {
    match command {
        Commands::Index(a) => index::index(a),
        #[cfg(feature = "embed")]
        Commands::Embed(a) => index::embed(a),
        Commands::List(a) => query::list(a),
        Commands::Find(a) => query::find(a),
        Commands::Sql(a) => query::sql(a),
        Commands::Repl(a) => query::repl(a),
        Commands::Show(a) => query::show(a),
        Commands::Export(a) => query::export(a),
        Commands::Tui(a) => query::tui(a),
        Commands::Stats(a) => maintenance::stats(a),
        Commands::Check(a) => maintenance::check(a),
        Commands::Vacuum(a) => maintenance::vacuum(a),
        Commands::Branch(a) => maintenance::branch(a),
        Commands::Backup(a) => backup::backup(a),
        Commands::Backups(a) => backup::backups(a),
        Commands::Restore(a) => backup::restore(a),
        Commands::Wal(a) => backup::wal(a),
        Commands::Key(a) => keys::key(a),
        Commands::Serve(a) => crate::serve::run(*a).await,
    }
}
