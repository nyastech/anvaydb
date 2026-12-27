//! V12a: moving all tenants of a store to new ones, up to a search that finds everything.

use std::path::Path;
use std::time::Instant;

use anvay_core::{Principal, Timestamp};
use serde::Serialize;
use serde_json::{Value, json};

use crate::data::{self, TENANTS};
use crate::erase::{Event, Events, PER_FACT, fill};
use crate::restore::{Space, choose, counts, different, erase, open, returned, timed, wrong};
use crate::server::Server;
use crate::{Args, Result, copy_to_disk, largest};

struct Workload {
    runs: usize,
    events: usize,
    erased: usize,
}

const FULL: Workload = Workload { runs: 5, events: 100_000, erased: 1_000 };
const SHORT: Workload = Workload { runs: 1, events: 4_000, erased: 40 };

/// The times and sizes are of all tenants together.
#[derive(Default, Serialize)]
pub struct Measurement {
    run: usize,
    events: usize,
    facts: usize,
    scopes: usize,
    tenants: usize,
    erased: usize,
    /// What is in the files of the source, and of the exports.
    source_bytes: u64,
    export_bytes: u64,
    /// `anvaydb export` and `anvaydb import`, each from its start to its end.
    export_s: f64,
    import_s: f64,
    /// From the start of the new server until it finds everything.
    index_s: f64,
    /// Events, receipts, jobs and changes.
    source: [usize; 4],
    imported: [usize; 4],
    looked_for: usize,
    /// Events and facts that are not the same in both stores.
    different: usize,
    /// Of the events that are left, those that something did not find, or found without need.
    wrong: usize,
    /// How often something erased was found.
    returned: usize,
}

/// Lets the caller of the benchmark use an imported store, since it brings no credentials.
fn let_in(folder: &Path, tenant: usize, id: uuid::Uuid) -> Result<()> {
    let principal = Principal::parse("agent:bench")?;
    Ok(open(folder)?.add_credential(id, &principal, &data::token(tenant), None)?)
}

/// A source, and what is known about it.
struct Source<'a> {
    args: &'a Args,
    folder: &'a Path,
    events: &'a Events,
    erased: &'a [(usize, &'a [Event])],
}

impl Source<'_> {
    /// Exports and imports a tenant, and adds what that took and gave.
    async fn transfer(&self, tenant: usize, found: &mut Measurement) -> Result<()> {
        let (program, own) = (&self.args.server, tenant..tenant + 1);
        let id = {
            let store = open(self.folder)?;
            store.authenticate(&data::token(tenant), Timestamp::from_micros(0))?.tenant()
        };
        let new = tempfile::tempdir_in(&self.args.work_dir)?;
        let (files, data) = (new.path().join("export"), new.path().join("data"));
        let at = files.display().to_string();
        let options = ["--to", &at, "--tenant", &id.to_string()].map(str::to_owned);
        found.export_s += timed(program, "export", self.folder, &options)?;
        found.export_bytes += Space::of(&files)?.written;
        found.import_s += timed(program, "import", &data, &["--from".to_owned(), at])?;
        let_in(&data, tenant, id)?;
        let start = Instant::now();
        let server = Server::start(program, &data)?;
        // The first workspaces are of one tenant each.
        server.wait_searchable_in(tenant).await?;
        found.index_s += start.elapsed().as_secs_f64();
        let (wrong, looked_for) = wrong(&server, self.events, self.erased, &own).await?;
        found.wrong += wrong;
        found.looked_for += looked_for;
        let erased = self.erased.iter().filter(|(place, _)| data::tenant(*place) == tenant);
        let erased: Vec<_> = erased.copied().collect();
        found.returned += returned(&server, &erased).await?;
        drop(server);
        let (old, new) = (open(self.folder)?, open(&data)?);
        for (sums, store) in [(&mut found.source, &old), (&mut found.imported, &new)] {
            let counts = counts(store, own.clone())?;
            sums.iter_mut().zip(counts).for_each(|(sum, count)| *sum += count);
        }
        found.different += different(&old, &new, self.events, &own)?;
        Ok(())
    }
}

async fn measure(
    args: &Args, filled: &Path, run: usize, workload: &Workload, events: &Events,
) -> Result<Measurement> {
    let source = copy_to_disk(filled, &args.work_dir)?;
    let chosen = choose(events, workload.erased);
    let server = Server::start(&args.server, source.path())?;
    server.wait_searchable().await?;
    erase(&server, &chosen).await?;
    drop(server);
    let mut found = Measurement {
        run,
        events: workload.events,
        facts: workload.events.div_ceil(PER_FACT),
        scopes: data::WORKSPACES,
        tenants: TENANTS,
        erased: chosen.iter().map(|(_, events)| events.len()).sum(),
        source_bytes: Space::of(&source.path().join("db"))?.written,
        ..Measurement::default()
    };
    let source = Source { args, folder: source.path(), events, erased: &chosen };
    for tenant in 0..TENANTS {
        source.transfer(tenant, &mut found).await?;
    }
    Ok(found)
}

pub async fn run(args: &Args, results: &mut Vec<Measurement>) -> Result<()> {
    let workload = if args.full { &FULL } else { &SHORT };
    let filled = tempfile::tempdir_in(&args.fill_dir)?;
    let events = fill(&args.server, filled.path(), workload.events).await?;
    for run in 0..workload.runs {
        results.push(measure(args, filled.path(), run, workload, &events).await?);
    }
    Ok(())
}

#[allow(clippy::cast_precision_loss)]
pub fn metrics(results: &[Measurement]) -> Value {
    let differ = |run: &Measurement| {
        let pairs = run.source.iter().zip(run.imported);
        let records: usize = pairs.map(|(old, new)| old.abs_diff(new)).sum();
        records + run.different + run.wrong
    };
    let all_s = |run: &Measurement| run.export_s + run.import_s + run.index_s;
    let ratio = |run: &Measurement| run.export_bytes as f64 / run.source_bytes as f64;
    json!({
        "transfer_runs": results.len(),
        "transfer_max_s": largest(results.iter().map(all_s)),
        "export_ratio_max": largest(results.iter().map(ratio)),
        "record_mismatches": results.iter().map(differ).sum::<usize>(),
        "erased_returned": results.iter().map(|run| run.returned).sum::<usize>(),
    })
}
