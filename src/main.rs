mod content;
mod domain;
mod files;
mod last_request;
mod link_generator;
mod links;
mod metadata;
mod pages;
mod parameters;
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

    domain::Database::create(DATABASE)?;
    let mut database = domain::Database::open(DATABASE)?;
    database.add_links(&seeds)?;

    let mut scheduler = scheduler::Scheduler::new(parameters, database, files::Files::new(FILES))?;
    for url in seeds {
        scheduler.add(url);
    }
    scheduler.run().await
}
