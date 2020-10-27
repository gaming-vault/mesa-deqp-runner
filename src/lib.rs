#[macro_use]
extern crate lazy_static;
mod parse_deqp;

use anyhow::{Context, Result};
use log::*;
use parse_deqp::{DeqpStatus, DeqpTestResult};
use rand::rngs::StdRng;
use rand::seq::SliceRandom;
use rand::SeedableRng;
use rayon::prelude::*;
use regex::RegexSet;
use std::collections::HashMap;
use std::fmt;
use std::fs::File;
use std::io::prelude::*;
use std::io::{BufReader, BufWriter};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::str::FromStr;
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

// Wrapper for displaying a duration in h:m:s (integer seconds, rounded down)
struct HMSDuration {
    duration: Duration,
}
impl fmt::Display for HMSDuration {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let mut secs = self.duration.as_secs();
        let mut has_hours = false;
        if secs >= 3600 {
            write!(f, "{}:", secs / 3600)?;
            secs %= 3600;
            has_hours = true;
        }
        if secs >= 60 {
            if has_hours {
                write!(f, "{:02}:", secs / 60)?;
            } else {
                write!(f, "{}:", secs / 60)?;
            }
            secs %= 60;
        }
        write!(f, "{}", secs)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RunnerStatus {
    Pass,
    Fail,
    Skip,
    Crash,
    Warn,
    Missing,
}

impl FromStr for RunnerStatus {
    type Err = anyhow::Error;

    // Parses the status name from dEQP's output.
    fn from_str(input: &str) -> Result<RunnerStatus, Self::Err> {
        match input {
            "Pass" => Ok(RunnerStatus::Pass),
            "Fail" => Ok(RunnerStatus::Fail),
            "Crash" => Ok(RunnerStatus::Crash),
            "Skip" => Ok(RunnerStatus::Skip),
            "Warn" => Ok(RunnerStatus::Warn),
            "Missing" => Ok(RunnerStatus::Missing),
            _ => anyhow::bail!("unknown runner status '{}'", input),
        }
    }
}

impl RunnerStatus {
    pub fn is_success(&self) -> bool {
        match self {
            RunnerStatus::Pass | RunnerStatus::Skip | RunnerStatus::Warn => true,
            RunnerStatus::Fail | RunnerStatus::Crash | RunnerStatus::Missing => false,
        }
    }
}
impl fmt::Display for RunnerStatus {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            RunnerStatus::Pass => "Pass",
            RunnerStatus::Fail => "Fail",
            RunnerStatus::Skip => "Skip",
            RunnerStatus::Crash => "Crash",
            RunnerStatus::Warn => "Warn",
            RunnerStatus::Missing => "Missing",
        })
    }
}

#[derive(Debug)]
pub struct RunnerResult {
    pub status: RunnerStatus,
    pub duration: Duration,
}

// For comparing equality, we ignore the test runtime (particularly of use for the unit tests )
impl PartialEq for RunnerResult {
    fn eq(&self, other: &Self) -> bool {
        self.status == other.status
    }
}
pub struct RunnerThreadState {
    pub caselist_id: u32,
    pub run_id: u32,
}

#[derive(Default, PartialEq, Debug)]
pub struct ResultCounts {
    pub pass: u32,
    pub fail: u32,
    pub skip: u32,
    pub crash: u32,
    pub warn: u32,
    pub missing: u32,
    pub total: u32,
}
impl ResultCounts {
    pub fn new() -> ResultCounts {
        Default::default()
    }
    pub fn increment(&mut self, s: RunnerStatus) {
        match s {
            RunnerStatus::Pass => self.pass += 1,
            RunnerStatus::Fail => self.fail += 1,
            RunnerStatus::Skip => self.skip += 1,
            RunnerStatus::Crash => self.crash += 1,
            RunnerStatus::Warn => self.warn += 1,
            RunnerStatus::Missing => self.missing += 1,
        }
        self.total += 1;
    }
}
impl fmt::Display for ResultCounts {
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

pub struct RunnerResults {
    pub tests: HashMap<String, RunnerResult>,
    pub result_counts: ResultCounts,
    pub time: Instant,
}

impl RunnerResults {
    pub fn new() -> RunnerResults {
        Default::default()
    }

    pub fn record_result(&mut self, test: String, result: RunnerResult) {
        self.result_counts.increment(result.status);
        self.tests.insert(test, result);
    }

    pub fn is_success(&self) -> bool {
        self.tests
            .iter()
            .all(|(_, result)| result.status.is_success())
    }

    pub fn write_results<W: Write>(&self, writer: &mut W) -> Result<()> {
        let mut sorted: Vec<_> = self.tests.iter().collect();
        sorted.sort_by(|x, y| (*x).0.cmp((*y).0));

        let mut writer = BufWriter::new(writer);
        for (test, result) in sorted {
            writeln!(
                writer,
                "{},{},{}",
                test,
                result.status,
                result.duration.as_secs_f32()
            )?;
        }
        Ok(())
    }

    pub fn write_failures<W>(&self, writer: &mut W) -> Result<()>
    where
        W: Write,
    {
        let mut sorted: Vec<_> = self.tests.iter().collect();
        sorted.sort_by(|x, y| (*x).0.cmp((*y).0));

        let mut writer = BufWriter::new(writer);
        for (test, result) in sorted {
            if !result.status.is_success() {
                writeln!(writer, "{},{}", test, result.status,)?;
            }
        }
        Ok(())
    }

    pub fn from_csv<R: Read>(r: &mut R) -> Result<RunnerResults>
    where
        R: Read,
    {
        let mut rdr = csv::ReaderBuilder::new().has_headers(false).from_reader(r);

        let mut results = RunnerResults::new();
        for record in rdr.records() {
            let record = record?;

            let duration = if record.len() >= 3 {
                record[2].parse()?
            } else {
                0.0
            };

            let result = RunnerResult {
                status: record[1].parse()?,
                duration: Duration::from_secs_f32(duration),
            };
            results.record_result(record[0].to_string(), result);
        }
        Ok(results)
    }
}
impl Default for RunnerResults {
    fn default() -> RunnerResults {
        RunnerResults {
            tests: Default::default(),
            result_counts: Default::default(),
            time: Instant::now(),
        }
    }
}
pub trait Deqp {
    fn skips(&self) -> Option<&RegexSet>;
    fn run(&self, thread: &RunnerThreadState, tests: Vec<String>) -> Result<Vec<DeqpTestResult>>;
    fn see_more(&self, thread: &RunnerThreadState) -> String;
    fn status_update(&self, results: &RunnerResults, total_tests: u32);

    fn results_collection(
        &self,
        run_results: &mut RunnerResults,
        total_tests: u32,
        receiver: Receiver<Result<HashMap<String, RunnerResult>>>,
    ) {
        self.status_update(run_results, total_tests);
        for group_results in receiver {
            match group_results {
                Ok(group_results) => {
                    for (test, status) in group_results {
                        assert!(!run_results.tests.contains_key(&test));

                        run_results.record_result(test, status);
                    }
                }
                Err(e) => {
                    println!("Error: {}", e);
                }
            }
            self.status_update(run_results, total_tests);
        }
    }

    fn skip_test(&self, test: &str) -> bool {
        if let Some(skips) = self.skips() {
            skips.is_match(test)
        } else {
            false
        }
    }

    fn process_caselist(
        &self,
        tests: Vec<String>,
        caselist_id: u32,
    ) -> Result<HashMap<String, RunnerResult>> {
        let mut caselist_results: HashMap<String, RunnerResult> = tests
            .iter()
            .map(|x| {
                (
                    x.clone(),
                    RunnerResult {
                        status: if self.skip_test(x) {
                            RunnerStatus::Skip
                        } else {
                            RunnerStatus::Missing
                        },
                        duration: Default::default(),
                    },
                )
            })
            .collect();

        let mut thread_state = RunnerThreadState {
            caselist_id,
            run_id: 0,
        };

        loop {
            let mut tests: Vec<String> = caselist_results
                .iter()
                .filter_map(|(k, v)| {
                    if v.status == RunnerStatus::Missing {
                        Some(k.clone())
                    } else {
                        None
                    }
                })
                .collect();

            if tests.is_empty() {
                break;
            }

            // Sort the caselists within test groups.  dEQP runs tests in sorted order, and when one
            // is debugging a failure in one case in a caselist, it can be nice to be able to easily trim
            // all of the caselist appearing after the failure, to reduce runtime.
            tests.sort();

            let results = self.run(&thread_state, tests)?;
            // If we made no more progress on the whole caselist,
            // then dEQP doesn't know about some of our tests and they'll stay Missing.
            if results.is_empty() {
                break;
            }
            for result in results {
                let status = match result.status {
                    DeqpStatus::Pass => RunnerStatus::Pass,
                    DeqpStatus::Fail => RunnerStatus::Fail,
                    DeqpStatus::NotSupported => RunnerStatus::Skip,
                    DeqpStatus::Crash => RunnerStatus::Crash,
                    DeqpStatus::CompatibilityWarning | DeqpStatus::QualityWarning => {
                        RunnerStatus::Warn
                    }
                };

                if !status.is_success() {
                    error!(
                        "Test {}: {}: {}",
                        result.name,
                        status,
                        self.see_more(&thread_state)
                    );
                }

                caselist_results.insert(
                    result.name,
                    RunnerResult {
                        status,
                        duration: result.duration,
                    },
                );
            }

            thread_state.run_id += 1;
        }

        Ok(caselist_results)
    }
}

pub struct DeqpCommand {
    pub deqp: PathBuf,
    pub args: Vec<String>,
    pub output_dir: PathBuf,
    pub skips: Option<RegexSet>,
}

fn write_caselist_file(filename: &Path, tests: Vec<String>) -> Result<()> {
    let file = File::create(filename)
        .with_context(|| format!("creating temp caselist file {}", filename.display()))?;
    let mut file = BufWriter::new(file);

    for test in tests {
        file.write(test.as_bytes())
            .context("writing temp caselist")?;
        file.write(b"\n").context("writing temp caselist")?;
    }
    Ok(())
}

fn add_filename_arg(args: &mut Vec<String>, arg: &str, path: &Path) -> Result<()> {
    args.push(format!(
        "{}={}",
        arg,
        path.to_str()
            .with_context(|| format!("filename to utf8 for {}", path.display()))?
    ));
    Ok(())
}

impl DeqpCommand {
    fn thread_file_path(&self, thread: &RunnerThreadState, suffix: &str) -> Result<PathBuf> {
        // deqp must be run from its directory, so make sure all the filenames we pass in are absolute.
        let output_dir = self.output_dir.canonicalize()?;

        Ok(output_dir.join(format!("c{}.{}", thread.caselist_id, suffix)))
    }
}

pub fn split_tests_to_groups(mut test_names: Vec<String>) -> Vec<(u32, Vec<String>)> {
    // Shuffle the test groups using a deterministic RNG so that every run gets the same shuffle.
    test_names.shuffle(&mut StdRng::from_seed([0x3bu8; 32]));

    // Make test groups of 128 tests, or 1/32nd of the remaining tests once we near completion.
    let mut test_groups: Vec<(u32, Vec<String>)> = Vec::new();
    let mut remaining = test_names.len();
    let mut i = 0u32;
    while remaining != 0 {
        let group_len = usize::min(usize::max(remaining / 32, 1), 128);
        remaining -= group_len;

        test_groups.push((i, test_names.split_off(remaining)));
        i += 1;
    }

    test_groups
}

impl Deqp for DeqpCommand {
    fn run(&self, thread: &RunnerThreadState, tests: Vec<String>) -> Result<Vec<DeqpTestResult>> {
        let caselist_path =
            self.thread_file_path(&thread, format!("r{}.caselist.txt", thread.run_id).as_str())?;
        let qpa_path =
            self.thread_file_path(&thread, format!("r{}.qpa", thread.run_id).as_str())?;
        let cache_path = self.thread_file_path(&thread, "shader_cache")?;

        write_caselist_file(&caselist_path, tests)?;

        let mut args: Vec<String> = Vec::new();

        add_filename_arg(&mut args, "--deqp-caselist-file", &caselist_path)?;
        add_filename_arg(&mut args, "--deqp-log-filename", &qpa_path)?;
        args.push("--deqp-log-flush=disable".to_string());

        // The shader cache is not multiprocess safe, use one per
        // thread.  However, since we're spawning lots of separate dEQP
        // runs, disable truncation (which would otherwise mean we only
        // get caching within a single run_block(), which is pretty
        // small).
        add_filename_arg(&mut args, "--deqp-shadercache-filename", &cache_path)?;
        args.push("--deqp-shadercache-truncate=disable".to_string());

        // Add on the user's specified deqp arguments.
        for arg in &self.args {
            args.push(arg.clone());
        }

        let mut child = Command::new(&self.deqp)
            .current_dir(self.deqp.parent().unwrap_or_else(|| Path::new("/")))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::null())
            .args(args)
            .spawn()
            .with_context(|| format!("Failed to spawn {}", &self.deqp.display()))?;

        let stdout = BufReader::new(child.stdout.as_mut().context("opening stdout")?);
        let deqp_results = parse_deqp::parse_deqp_results(stdout).context("parsing results")?;

        child.wait().context("Waiting for process to terminate")?;

        let stderr = BufReader::new(child.stderr.as_mut().context("opening stderr")?);
        for line in stderr.lines() {
            println!("dEQP error: {}", line?);
        }

        Ok(deqp_results)
    }

    fn see_more(&self, thread: &RunnerThreadState) -> String {
        // This is the same as run() did, so we should be safe to unwrap.
        let qpa_path = self
            .output_dir
            .join(format!("c{}.r{}.qpa", thread.caselist_id, thread.run_id).as_str());
        format!("See {:?}", qpa_path)
    }

    fn status_update(&self, results: &RunnerResults, total_tests: u32) {
        let duration = results.time.elapsed();

        print!(
            "{}, Duration: {duration}",
            results.result_counts,
            duration = HMSDuration { duration },
        );

        // If we have some tests completed, use that to estimate remaining runtime.
        let duration = duration.as_secs_f32();
        if results.result_counts.total != 0 {
            let average_test_time = duration / results.result_counts.total as f32;
            let remaining = average_test_time * (total_tests - results.result_counts.total) as f32;

            print!(
                ", Remaining: {}",
                HMSDuration {
                    duration: Duration::from_secs_f32(remaining),
                }
            );
        }

        println!();
    }

    fn skips(&self) -> Option<&RegexSet> {
        self.skips.as_ref()
    }
}

// Splits the list of tests to groups and parallelize them across all cores, collecting results in
// a separate thread
pub fn parallel_deqp<D>(deqp: &D, tests: Vec<String>) -> Result<RunnerResults>
where
    D: Deqp,
    D: Sync,
{
    let test_count = tests.len();
    let test_groups = split_tests_to_groups(tests);

    let mut run_results = RunnerResults::new();

    // Make a channel for the parallel iterator to send results to, which is what will be
    // printing the console status output but also computing the run_results.
    let (sender, receiver) = channel::<Result<HashMap<String, RunnerResult>>>();

    rayon::scope(|s| {
        // Spin up the thread collecting and displaying our results.
        s.spawn(|_| deqp.results_collection(&mut run_results, test_count as u32, receiver));

        // Rayon parallel iterator takes our vector and spawns threads processing the test groups in it.
        test_groups
            .into_iter()
            .par_bridge()
            .try_for_each_with(sender, |sender, (i, tests)| {
                sender.send(deqp.process_caselist(tests, i))
            })
            .unwrap();

        // As we leave this scope, rayon will join all our threads.
    });

    Ok(run_results)
}

// Parses a deqp-runner regex set list.  We ignore empty lines and lines starting with "#", so you can
// leave notes in your skips/flakes lists about why.
pub fn parse_regex_set<I, S>(exprs: I) -> Result<RegexSet>
where
    S: AsRef<str>,
    I: IntoIterator<Item = S>,
{
    RegexSet::new(
        exprs
            .into_iter()
            .filter(|x| !x.as_ref().is_empty() && !x.as_ref().starts_with('#')),
    )
    .context("Parsing regex set")
}

#[derive(Default)]
// Mock dEQP runner with behavior based on the test name.
pub struct DeqpMock {
    pub skips: Option<RegexSet>,
}

impl DeqpMock {
    pub fn new() -> DeqpMock {
        Default::default()
    }
    pub fn skips(&self) -> Option<&RegexSet> {
        self.skips.as_ref()
    }

    pub fn with_skips<S>(&mut self, skips: S) -> &mut DeqpMock
    where
        S: AsRef<str>,
    {
        self.skips = Some(parse_regex_set(skips.as_ref().lines()).unwrap());
        self
    }
}

impl Deqp for DeqpMock {
    fn run(&self, _thread: &RunnerThreadState, tests: Vec<String>) -> Result<Vec<DeqpTestResult>> {
        // Sort the tests so we print results in order, same as real deqp.
        let mut tests = tests;
        tests.sort();

        let mut output = String::from("dEQP Mock starting\n");

        for test in tests {
            // Missing tests won't appear in the output at all.
            if test.contains("dEQP-GLES2.test.m.") {
                continue;
            }

            output = format!("{}Test case '{}'..\n", output, test);

            if test.contains("dEQP-GLES2.test.p.") {
                output += "  Pass (success case)\n";
            } else if test.contains("dEQP-GLES2.test.f.") {
                output += "  Fail (failure case)\n";
            } else if test.contains("dEQP-GLES2.test.s.") {
                output += "  NotSupported (skip case)\n";
            } else if test.contains("dEQP-GLES2.test.c.") {
                // In a crash, the output just stops before we get a result.
                break;
            } else {
                unimplemented!("unknown mock test name {}", test)
            }
        }

        parse_deqp::parse_deqp_results(output.as_bytes())
    }

    fn see_more(&self, _thread: &RunnerThreadState) -> String {
        "".to_string()
    }

    fn status_update(&self, _results: &RunnerResults, _total_tests: u32) {}

    fn skips(&self) -> Option<&RegexSet> {
        self.skips.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mocked_parallel_deqp(tests: Vec<String>) -> RunnerResults {
        let deqp = DeqpMock::new();
        parallel_deqp(&deqp, tests).unwrap()
    }

    #[test]
    fn many_passes() {
        let mut tests = Vec::new();
        for i in 0..1000 {
            tests.push(format!("dEQP-GLES2.test.p.{}", i));
        }

        let results = mocked_parallel_deqp(tests);
        assert_eq!(results.result_counts.pass, 1000);
    }
    #[test]
    fn many_passes_and_a_fail() {
        let mut tests = Vec::new();
        for i in 0..1000 {
            tests.push(format!("dEQP-GLES2.test.p.{}", i));
        }
        tests.push("dEQP-GLES2.test.f.foo".to_string());

        let results = mocked_parallel_deqp(tests);
        assert_eq!(results.result_counts.pass, 1000);
        assert_eq!(results.result_counts.fail, 1);
        assert_eq!(
            *results.tests.get("dEQP-GLES2.test.f.foo").unwrap(),
            RunnerResult {
                status: RunnerStatus::Fail,
                duration: Default::default()
            }
        );
    }

    #[test]
    fn crash() {
        let mut tests = Vec::new();
        for i in 0..100 {
            tests.push(format!("dEQP-GLES2.test.p.{}", i));
        }
        tests.push("dEQP-GLES2.test.c.foo".to_string());

        let results = mocked_parallel_deqp(tests);
        assert_eq!(results.result_counts.pass, 100);
        assert_eq!(results.result_counts.crash, 1);
        assert_eq!(
            *results.tests.get("dEQP-GLES2.test.c.foo").unwrap(),
            RunnerResult {
                status: RunnerStatus::Crash,
                duration: Default::default()
            }
        );
    }

    // Tests a run with a skips list like we might actually write in Mesa CI
    #[test]
    fn skip_crash() {
        let mut tests = Vec::new();
        for i in 0..100 {
            tests.push(format!("dEQP-GLES2.test.p.{}", i));
        }
        tests.push("dEQP-GLES2.test.c.foo".to_string());

        let results = parallel_deqp(
            DeqpMock::new().with_skips(
                "
# Skip all crashing tests

dEQP-GLES2.test.c.*
",
            ),
            tests,
        )
        .unwrap();

        assert_eq!(results.result_counts.pass, 100);
        assert_eq!(results.result_counts.crash, 0);
        assert_eq!(results.result_counts.skip, 1);
        assert_eq!(
            *results.tests.get("dEQP-GLES2.test.c.foo").unwrap(),
            RunnerResult {
                status: RunnerStatus::Skip,
                duration: Default::default()
            }
        );
    }
    #[test]
    fn missing() {
        let mut tests = Vec::new();
        for i in 0..100 {
            tests.push(format!("dEQP-GLES2.test.p.{}", i));
        }
        tests.push("dEQP-GLES2.test.m.foo".to_string());

        let results = mocked_parallel_deqp(tests);
        assert_eq!(results.result_counts.pass, 100);
        assert_eq!(results.result_counts.missing, 1);
        assert_eq!(
            *results.tests.get("dEQP-GLES2.test.m.foo").unwrap(),
            RunnerResult {
                status: RunnerStatus::Missing,
                duration: Default::default()
            }
        );
    }

    fn add_result(results: &mut RunnerResults, test: &str, status: RunnerStatus) {
        results.record_result(
            test.to_string(),
            RunnerResult {
                status,
                duration: Duration::new(0, 0),
            },
        );
    }

    #[test]
    fn results_is_success() {
        let mut results = RunnerResults::new();

        add_result(&mut results, "pass1", RunnerStatus::Pass);
        add_result(&mut results, "pass2", RunnerStatus::Pass);

        assert_eq!(results.is_success(), true);

        add_result(&mut results, "Crash", RunnerStatus::Crash);

        assert_eq!(results.is_success(), false);
    }

    #[test]
    fn hms_display() {
        assert_eq!(
            format!(
                "{}",
                HMSDuration {
                    duration: Duration::new(15, 20)
                }
            ),
            "15"
        );
        assert_eq!(
            format!(
                "{}",
                HMSDuration {
                    duration: Duration::new(0, 20)
                }
            ),
            "0"
        );
        assert_eq!(
            format!(
                "{}",
                HMSDuration {
                    duration: Duration::new(70, 20)
                }
            ),
            "1:10"
        );
        assert_eq!(
            format!(
                "{}",
                HMSDuration {
                    duration: Duration::new(3735, 20)
                }
            ),
            "1:02:15"
        );
    }

    // Tests round-tripping some results through csv formatting.
    #[test]
    fn results_serialization() {
        let mut tests = Vec::new();
        for i in 0..50 {
            tests.push(format!("dEQP-GLES2.test.p.{}", i));
        }
        for i in 0..30 {
            tests.push(format!("dEQP-GLES2.test.f.{}", i));
        }
        for i in 0..20 {
            tests.push(format!("dEQP-GLES2.test.s.{}", i));
        }
        for i in 0..10 {
            tests.push(format!("dEQP-GLES2.test.m.{}", i));
        }
        tests.push("dEQP-GLES2.test.c.foo".to_string());
        let results = mocked_parallel_deqp(tests);

        use std::io::Cursor;

        let mut results_file = Cursor::new(Vec::new());
        results.write_results(&mut results_file).unwrap();
        results_file.set_position(0);
        let read_results = RunnerResults::from_csv(&mut results_file).unwrap();
        assert_eq!(results.result_counts, read_results.result_counts);

        let mut results_file = Cursor::new(Vec::new());
        results.write_failures(&mut results_file).unwrap();
        results_file.set_position(0);
        let read_results = RunnerResults::from_csv(&mut results_file).unwrap();
        assert_eq!(0, read_results.result_counts.pass);
        assert_eq!(0, read_results.result_counts.skip);
        assert_eq!(results.result_counts.fail, read_results.result_counts.fail);
        assert_eq!(
            results.result_counts.crash,
            read_results.result_counts.crash
        );
    }
}
