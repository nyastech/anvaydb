//! The commands that move a tenant to another server.

use std::io::Write;
use std::path::PathBuf;

use anvay_export::{Exported, Identities, Imported, Wanted, export, import, is_within};
use anvay_worker::now;
use clap::Args;
use uuid::Uuid;

use crate::{Failure, open_existing};

#[derive(Args)]
pub struct ExportOptions {
    #[arg(long)]
    data_dir: PathBuf,
    /// A new or empty folder. It gets the contents of all events, unencrypted, and nothing
    /// that is erased later in the store is erased there. So keep it safe, and not for long.
    #[arg(long)]
    to: PathBuf,
    /// Needed only if the store has several.
    #[arg(long)]
    tenant: Option<Uuid>,
}

#[derive(Args)]
pub struct ImportOptions {
    /// The folder of an export.
    #[arg(long)]
    from: PathBuf,
    /// An empty folder, or one that an earlier try did not finish.
    #[arg(long)]
    data_dir: PathBuf,
    /// Another ID for the tenant. Without it, it keeps its own.
    #[arg(long)]
    tenant: Option<Uuid>,
    /// A JSON file with other names, such as `{"user:asha": "user:asha.rao"}`. The manifest
    /// of the export lists everyone it names. The contents of events are not changed.
    #[arg(long)]
    identities: Option<PathBuf>,
}

impl ExportOptions {
    pub fn run(self) -> Result<(), Failure> {
        let store = open_existing(&self.data_dir)?;
        if is_within(&self.to, &self.data_dir)? {
            return Err("the export would be in the data directory".into());
        }
        let Exported { tenant, events, bytes } = export(&store, self.tenant, &self.to, now())?;
        writeln!(
            std::io::stdout(),
            "exported tenant {tenant} with {events} events in {bytes} bytes. It has no credentials."
        )?;
        Ok(())
    }
}

impl ImportOptions {
    pub fn run(self) -> Result<(), Failure> {
        let names = self.identities.map(std::fs::read).transpose()?;
        let identities = names.map(|names| Identities::parse(&names)).transpose()?;
        let identities = identities.unwrap_or_default();
        let wanted = Wanted { tenant: self.tenant, identities, ..Wanted::default() };
        let Imported { store_id, tenant, events } =
            import(&self.from, &self.data_dir, wanted, now())?;
        writeln!(
            std::io::stdout(),
            "imported tenant {tenant} with {events} events to the new store {store_id}. Nobody\n\
             has a credential for it yet. Stop the server that it came from for good before\n\
             this one takes events, since nothing merges what both store."
        )?;
        Ok(())
    }
}
