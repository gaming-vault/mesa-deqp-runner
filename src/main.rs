#[macro_use]
extern crate lazy_static;
mod parse_deqp;

use anyhow::{Context, Result};
use rand::rngs::StdRng;
use rand::seq::SliceRandom;
use rand::SeedableRng;
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use structopt::StructOpt;

#[derive(Debug, StructOpt)]
#[structopt(
    version = "0.1.0",
    author = "Eric Anholt <eric@anholt.net>",
    about = "Runs dEQP in parallel"
)]
struct Opts {
    #[structopt(subcommand)]
    subcmd: SubCommand,
}

#[derive(Debug, StructOpt)]
enum SubCommand {
    #[structopt(name = "run")]
    Run(Run),
}

#[derive(Debug, StructOpt)]
struct Run {
    #[structopt(long = "deqp", help = "path to deqp binary")]
    deqp: PathBuf,

    #[structopt(
        long = "caselist",
        help = "path to deqp caselist (such as *-mustpass.txt)"
    )]
    caselist: PathBuf,
}

fn read_lines<P>(filename: P) -> Result<io::Lines<io::BufReader<File>>>
where
    P: AsRef<Path>,
{
    let file = File::open(&filename)
        .with_context(|| format!("opening filename: {}", filename.as_ref().display()))?;
    Ok(BufReader::new(file).lines())
}

fn main() -> Result<()> {
    let opts = Opts::from_args();

    match &opts.subcmd {
        SubCommand::Run(run) => {
            // Load all the test names from the caselist file
            let mut test_names: Vec<String> = read_lines(&run.caselist)
                .context("reading caselist")?
                .map(|x| x.context("reading line"))
                .collect::<Result<Vec<String>>>()?;

            // Shuffle the test groups using a deterministic RNG so that every run gets the same shuffle.
            test_names.shuffle(&mut StdRng::from_seed([0x3bu8; 32]));

            println!("{:?}", test_names)
        }
    }

    Ok(())
}
