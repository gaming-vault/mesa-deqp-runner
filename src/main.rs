#[macro_use]
extern crate lazy_static;
mod deqp_run;
mod parse_deqp;

use anyhow::{Context, Result};
use deqp_run::{deqp_run, RunnerThreadState};
use parse_deqp::DeqpStatus;
use rand::rngs::StdRng;
use rand::seq::SliceRandom;
use rand::SeedableRng;
use std::fs::{self, File};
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
pub struct Run {
    #[structopt(long, help = "path to deqp binary")]
    deqp: PathBuf,

    #[structopt(long, help = "path to deqp caselist (such as *-mustpass.txt)")]
    caselist: PathBuf,

    #[structopt(long = "output", help = "path to output directory")]
    output_dir: PathBuf,

    #[structopt(help = "arguments to deqp binary")]
    deqp_args: Vec<String>,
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

            // Make test groups of 128 tests, or 1/32nd of the remaining tests once we near completion.
            let mut test_groups: Vec<Vec<String>> = Vec::new();
            let mut remaining = test_names.len();
            while remaining != 0 {
                let group_len = usize::min(usize::max(remaining / 32, 1), 128);
                remaining -= group_len;
                test_groups.push(test_names.split_off(remaining));
            }

            fs::create_dir_all(&run.output_dir).context("creating output directory")?;

            let mut thread_state = RunnerThreadState {
                thread_id: 1,
                run_id: 0,
                options: &run,
            };
            for group in test_groups {
                deqp_run(&thread_state, group)?;
                thread_state.run_id += 1;
            }
        }
    }

    Ok(())
}
