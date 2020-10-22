#[macro_use]
extern crate lazy_static;
mod parse_deqp;

use anyhow::{Context, Result};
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
            let test_names: Vec<String> = read_lines(&run.caselist)
                .context("reading caselist")?
                .map(|x| x.context("reading line"))
                .collect::<Result<Vec<String>>>()?;

            println!("{:?}", test_names)
        }
    }

    Ok(())
}
