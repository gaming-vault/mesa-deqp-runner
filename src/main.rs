#[macro_use]
extern crate lazy_static;
mod deqp_run;
mod parse_deqp;

use anyhow::{Context, Result};
use deqp_run::{deqp_run, RunnerStatus, RunnerThreadState};
use parse_deqp::DeqpStatus;
use rand::rngs::StdRng;
use rand::seq::SliceRandom;
use rand::SeedableRng;
use rayon::prelude::*;
use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver};
use structopt::StructOpt;

pub struct StatusCounts {
    pass: u32,
    fail: u32,
    skip: u32,
    crash: u32,
    warn: u32,
    missing: u32,
}
impl StatusCounts {
    pub fn new() -> StatusCounts {
        StatusCounts {
            pass: 0,
            fail: 0,
            skip: 0,
            crash: 0,
            warn: 0,
            missing: 0,
        }
    }
    pub fn count(&mut self, s: RunnerStatus) {
        match s {
            RunnerStatus::Pass => self.pass += 1,
            RunnerStatus::Fail => self.fail += 1,
            RunnerStatus::Skip => self.skip += 1,
            RunnerStatus::Crash => self.crash += 1,
            RunnerStatus::Warn => self.warn += 1,
            RunnerStatus::Missing => self.missing += 1,
        }
    }
}
impl fmt::Display for StatusCounts {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "Pass: {pass} Fail: {fail}, Crash: {crash},  Warn: {warn}, Skip: {skip}, Missing: {missing}",
            pass = self.pass,
            fail = self.fail,
            crash = self.crash,
            warn = self.warn,
            skip = self.skip,
            missing = self.missing,
        )
    }
}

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

fn results_collection(
    run_results: &mut HashMap<String, RunnerStatus>,
    receiver: Receiver<Result<HashMap<String, RunnerStatus>>>,
) {
    for group_results in receiver {
        match group_results {
            Ok(group_results) => {
                for (k, v) in group_results {
                    assert!(!run_results.contains_key(&k));
                    run_results.insert(k, v);
                }
            }
            Err(e) => {
                println!("Erorr: {}", e);
            }
        }

        let counts = run_results.iter().fold(StatusCounts::new(), |mut s, x| {
            s.count(*x.1);
            s
        });
        println!("{}", counts);
    }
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
            let mut test_groups: Vec<(u32, Vec<String>)> = Vec::new();
            let mut remaining = test_names.len();
            let mut i = 0u32;
            while remaining != 0 {
                let group_len = usize::min(usize::max(remaining / 32, 1), 128);
                remaining -= group_len;
                let mut group = test_names.split_off(remaining);
                // Sort the caselists within test groups.  dEQP runs tests in sorted order, and when one
                // is debugging a failure in one case in a caselist, it can be nice to be able to easily trim
                // all of the caselist appearing after the failure, to reduce runtime.
                group.sort();
                test_groups.push((i, group));
                i += 1;
            }

            fs::create_dir_all(&run.output_dir).context("creating output directory")?;

            let mut run_results: HashMap<String, RunnerStatus> = HashMap::new();

            // Make a channel for the parallel iterator to send results to, which is what will be
            // printing the console status output but also computing the run_results.
            let (sender, receiver) = channel::<Result<HashMap<String, RunnerStatus>>>();

            rayon::scope(|s| {
                // Spin up the thread collecting and displaying our results.
                s.spawn(|_| results_collection(&mut run_results, receiver));

                // Rayon parallel iterator takes our vector and spawns threads processing the test groups in it.
                test_groups
                    .into_iter()
                    .par_bridge()
                    .try_for_each_with(sender, |sender, (i, tests)| {
                        let thread_state = RunnerThreadState {
                            caselist_id: i,
                            run_id: 0,
                            options: &run,
                        };
                        sender.send(deqp_run(&thread_state, tests))
                    })
                    .unwrap();

                // As we leave this scope, rayon will join all our threads.
            });
        }
    }

    Ok(())
}
