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

use std::error::Error;

const DATABASE: &str = "crawl.db";
const FILES: &str = "files";

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    let parameters = parameters::load("parameters.json")?;
    let seeds = seed_urls::load("seeds.txt")?;
    let links = link_generator::LinkGenerator::new(
        parameters::load_list("blacklist.json")?,
        parameters::load_list("tracking.json")?,
        &parameters,
    );

    domain::Database::create(DATABASE)?;
    let mut database = domain::Database::open(DATABASE)?;
    database.reset_pending()?;
    let files = files::Files::new(FILES);

    let mut scheduler = scheduler::Scheduler::new(parameters, database, files, links)?;
    scheduler.add_seeds(&seeds)?;
    scheduler.run().await
}
