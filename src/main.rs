mod content;
mod domain;
mod files;
mod last_request;
mod link_generator;
mod links;
mod metadata;
mod pages;
mod parameters;
mod parser;
mod request;
mod robots;
mod scheduler;
mod seed_urls;
mod synth_data;

use std::{error::Error, process, thread};

use crate::{
    domain::Database, files::Files, link_generator::LinkGenerator, parameters::Parameters,
    scheduler::Scheduler,
};

const DATABASE: &str = "crawl.db";
const FILES: &str = "files";

fn main() -> Result<(), Box<dyn Error>> {
    let parameters = parameters::load("parameters.json")?;
    let seeds = seed_urls::load("seeds.txt")?;
    let workers = thread::available_parallelism()?.get();

    Database::create(DATABASE)?;
    let mut database = Database::open(DATABASE)?;
    database.share = parameters.share.clone();
    database.reset_pending()?;
    database.reset_workers(workers)?;
    database.reset_turns()?;
    database.add_files_bytes(0, Files::new(FILES).size()?)?;
    link_generator(&parameters, 0, workers)?.record(&mut database, &seeds)?;

    println!("{workers} workers");
    let threads: Vec<_> = (0..workers)
        .map(|worker| {
            let parameters = parameters.for_worker(worker, workers);
            thread::spawn(move || {
                // The others would wait forever for a worker that has failed.
                if let Err(error) = run_worker(parameters, worker, workers) {
                    eprintln!("worker {worker}: {error}");
                    process::exit(1);
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().map_err(|_| "a worker panicked")?;
    }
    Ok(())
}

/// One worker: its own copy of every component, sharing only the database.
fn run_worker(
    parameters: Parameters,
    worker: usize,
    workers: usize,
) -> Result<(), Box<dyn Error>> {
    let links = link_generator(&parameters, worker, workers)?;
    let database = Database::open(DATABASE)?;
    let mut scheduler = Scheduler::new(parameters, database, Files::new(FILES), links)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(scheduler.run())
}

fn link_generator(
    parameters: &Parameters,
    worker: usize,
    workers: usize,
) -> Result<LinkGenerator, Box<dyn Error>> {
    Ok(LinkGenerator::new(
        parameters::load_list("blacklist.json")?,
        parameters::load_list("tracking.json")?,
        parameters,
        worker,
        workers,
    ))
}
