//! deqp_runner consists of this library crate for supporting parallel testing
//! of various test suites (dEQP, piglit, gtest, IGT GPU Tools) using baseline
//! expectations plus known flakes, plus several binary commands for invoking
//! this library.
//!
//! Adding a new test suite should be a matter of:
//! - Add a `parse_testsuite` module for parsing the output of your test suite
//!   and turning it into a [TestStatus].
//! - Add a `testsuite_command` module implementing [TestCommand] for invoking
//!   your test suite.
//! - Add at least one of:
//!   - `bin/testsuite.rs` binary to call [parallel_test] on your [TestCommand].
//!   - `bin/deqp.rs` support to read a description of your to run your
//!     testsuite from a `suite.toml` file and generate test groups for it along
//!     with the other testsuites in `SuiteConfig`.  This is useful if a user
//!     would want to run your testsuite along with others all at once with one
//!     summary at the end.
//! - Probably:
//!   - Add a `mock` subcommand in your bin/testsuite.rs that pretends to be
//!     your testsuite binary (for integration testing without having the
//!     testsuite installed) with whatever interesting behaviors your testsuite
//!     has you might want to test (timeouts, crashes, flakiness).
//!   - `tests/integration/testsuite_runner.rs` module to test calling your
//!     `bin/testsuite.rs` command, passing in testsuite.rs's built binary path
//!     as the testsuite to call with the Mock subcommand.

// Don't clippy complain about features that aren't in our MSRV (1.66 in CI testing)
#![allow(unknown_lints)]
#![allow(clippy::manual_div_ceil)]

#[macro_use]
extern crate lazy_static;
pub mod cl_cts_command;
pub mod deqp_command;
pub mod fluster_command;
pub mod gtest_command;
pub mod igt_command;
pub mod mock_deqp;
pub mod mock_fluster;
pub mod mock_gtest;
pub mod mock_igt;
pub mod mock_piglit;
pub mod mock_skqp;
pub mod parse;
pub mod parse_cl_cts;
mod parse_deqp;
pub mod parse_fluster;
pub mod parse_igt;
pub mod parse_piglit;
pub mod parse_skqp;
pub mod parse_vkd3d;
pub mod piglit_command;
mod runner_results;
pub mod skqp_command;
mod test_status;
mod timeout;
pub mod vkd3d_command;

use anyhow::bail;
pub use runner_results::*;

pub use crate::test_status::{CaselistResult, TestResult, TestStatus};
use anyhow::{Context, Result};
use log::*;
use rand::rngs::StdRng;
use rand::seq::SliceRandom;
use rand::SeedableRng;
use rayon::prelude::*;
use regex::RegexSet;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::File;
use std::io::prelude::*;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;
use structopt::StructOpt;
use timeout::{TimeoutChildExt, TimeoutChildStdout, Timer};
use zstd::stream::read::Decoder;

fn parse_key_val<T, U>(s: &str) -> Result<(T, U), Box<dyn std::error::Error>>
where
    T: std::str::FromStr,
    T::Err: std::error::Error + 'static,
    U: std::str::FromStr,
    U::Err: std::error::Error + 'static,
{
    let pos = s
        .find('=')
        .ok_or_else(|| format!("invalid KEY=value: no `=` found in `{}`", s))?;
    Ok((s[..pos].parse()?, s[pos + 1..].parse()?))
}

fn escape_dots_if_no_regex(input: &str) -> String {
    // Define regex characters that indicate a regex pattern is present
    let regex_chars = "*+?()[]{}|^$\\";
    let trimmed = input.trim();
    // Check if the input contains any regex characters
    if trimmed.chars().any(|c| regex_chars.contains(c)) {
        // Return the original string if regex patterns are detected
        trimmed.to_string()
    } else {
        // Escape dots if no regex patterns are found
        trimmed.replace('.', "\\.")
    }
}

/// CLI/toml options for how tests get split into the caselists handed to each
/// test binary invocation, for test types that run multiple tests per
/// invocation.
#[derive(Clone, Debug, Default, Deserialize, StructOpt)]
pub struct TestGroupConfig {
    #[structopt(
        long,
        help = "Starting number of tests to include in each test binary invocation (mitigates startup overhead)"
    )]
    #[serde(default)]
    pub tests_per_group: Option<usize>,

    #[structopt(
        long,
        help = "Fill each test binary invocation's caselist with tests drawn from across the whole test list, instead of a contiguous range of the sorted test list (slower, but exercises driver state transitions more)"
    )]
    #[serde(default)]
    pub no_contiguous_caselists: bool,
}

impl TestGroupConfig {
    /// Default tests_per_group when neither the user nor the test type picked one.
    pub const DEFAULT_TESTS_PER_GROUP: usize = 500;

    /// Config for running each test in its own invocation.
    pub fn single_test() -> TestGroupConfig {
        TestGroupConfig {
            tests_per_group: Some(1),
            // With one test per group, sorting would only change the order
            // tests get run in, and shuffled order load-balances better.
            no_contiguous_caselists: true,
        }
    }

    /// Returns a copy with tests_per_group set to `default` if the user didn't
    /// specify it.
    pub fn with_default_tests_per_group(&self, default: usize) -> TestGroupConfig {
        TestGroupConfig {
            tests_per_group: Some(self.tests_per_group.unwrap_or(default)),
            ..self.clone()
        }
    }
}

// Cross test-type CLI/toml options
#[derive(Clone, Debug, Deserialize, StructOpt)]
pub struct SubRunConfig {
    #[structopt(
        long,
        help = "path to baseline results (such as output/failures.csv from another run)"
    )]
    #[serde(default)]
    pub baseline: Option<PathBuf>,

    #[structopt(
        long,
        help = "path to file of regexes of tests to skip running (for runtime or stability reasons)"
    )]
    #[serde(default)]
    pub skips: Vec<PathBuf>,

    #[structopt(
        long,
        help = "path to file of regexes of tests to assume any failures in those tests are flaky results (but still run them, for long-term status tracking)"
    )]
    #[serde(default)]
    pub flakes: Vec<PathBuf>,

    #[structopt(
        long,
        help = "path to file of regexes of tests to run single-threaded after other tests complete (for resource management reasons)"
    )]
    #[serde(default)]
    pub single_thread: Vec<PathBuf>,

    #[structopt(
        short = "t",
        long = "include-tests",
        help = "regexes of tests to include (non-matching tests are skipped)"
    )]
    #[serde(default)]
    pub include: Vec<String>,

    #[structopt(
        long,
        default_value = "60.0",
        help = "per-test timeout in floating point seconds"
    )]
    #[serde(default)]
    pub timeout: f32,

    #[structopt(long, default_value = "1", help = "Runs 1 out of every N tests.")]
    #[serde(default)]
    pub fraction: usize,

    #[structopt(
        long,
        default_value = "1",
        help = "Skips the first N-1 tests in the test list before applying --fraction (useful for running N/M fraction of the test list across multiple devices)."
    )]
    #[serde(default)]
    pub fraction_start: usize,

    #[structopt(
        parse(try_from_str = parse_key_val),
        long = "env",
        help = "Environment variables to set when invoking the test process"
    )]
    #[serde(with = "tuple_vec_map", default)]
    pub env: Vec<(String, String)>,

    #[structopt(
        long,
        help = "Name to be used to associate with test results. It only affects the `run` subcommand."
    )]
    #[serde(default)]
    pub name: Option<String>,

    /// Prefix to add to the test names in sub runs in a --suite configuration.
    #[structopt(skip)]
    pub prefix: Option<String>,
}

impl Default for SubRunConfig {
    fn default() -> Self {
        Self {
            baseline: None,
            skips: vec![],
            flakes: vec![],
            single_thread: vec![],
            include: vec![],
            fraction: 1,
            fraction_start: 1,
            timeout: 0.0,
            env: vec![],
            name: None,
            prefix: None,
        }
    }
}

// Top-level commandline run/suite options.  Except for env, which ought to be
// in SubRunConfig but I found hard to get matched up between toml and structopt
// parsing.
#[derive(Debug, StructOpt)]
pub struct CommandLineRunOptions {
    #[structopt(long = "output", help = "path to output directory")]
    pub output_dir: PathBuf,

    #[structopt(flatten)]
    pub sub_config: SubRunConfig,

    #[structopt(
        short = "j",
        long,
        default_value = "0",
        help = "Number of processes to invoke in parallel (default 0 = number of CPUs in system)"
    )]
    pub jobs: usize,

    #[structopt(
        long,
        default_value = "25",
        help = "Number of fails or flakes to print in the summary line (0 = no limit)"
    )]
    pub summary_limit: usize,

    #[structopt(
        parse(from_occurrences),
        short = "v",
        long,
        help = "Enable verbose mode (-v, -vv, -vvv, etc)"
    )]
    pub verbose: usize,

    #[structopt(
        long,
        help = "Optional path to store the deqp-vk and vkd3d .shader_cache files.  Must not be shared with any other deqp-runner invocations in progress."
    )]
    shader_cache_dir: Option<PathBuf>,

    #[structopt(long, help = "Enable log timestamps (sec, ms, ns)")]
    pub timestamp: Option<stderrlog::Timestamp>,
    #[structopt(
        long,
        help = "Saves log files for expected failures along with new ones"
    )]
    pub save_xfail_logs: bool,

    #[structopt(
        long,
        help = "Stop execution after N+1 failures. Expected failures are not counted"
    )]
    pub max_fails: Option<usize>,
}

impl CommandLineRunOptions {
    pub fn setup(&self) -> Result<()> {
        stderrlog::new()
            .module(module_path!())
            .verbosity(self.verbose)
            .timestamp(self.timestamp.unwrap_or(stderrlog::Timestamp::Off))
            .init()
            .unwrap();

        if self.jobs > 0 {
            rayon::ThreadPoolBuilder::new()
                .num_threads(self.jobs)
                .build_global()
                .unwrap();
        }

        if self.sub_config.fraction < 1 {
            eprintln!("--fraction must be >= 1.");
            std::process::exit(1);
        }
        if self.sub_config.fraction_start < 1 {
            eprintln!("--fraction_start must be >= 1.");
            std::process::exit(1);
        }

        std::fs::create_dir_all(&self.output_dir).context("creating output directory")?;

        Ok(())
    }

    pub fn baseline(&self) -> Result<RunnerResults> {
        read_baseline(self.sub_config.baseline.as_ref())
    }

    pub fn shader_cache_dir(&self) -> &PathBuf {
        self.shader_cache_dir.as_ref().unwrap_or(&self.output_dir)
    }
}

// Common runtime configuration of a test suite sub-run.
pub struct TestConfiguration {
    pub output_dir: PathBuf,
    pub shader_cache_dir: PathBuf,
    pub skips: RegexSet,
    pub flakes: RegexSet,
    pub single_thread: RegexSet,
    pub baseline: RunnerResults,
    pub timeout: Duration,
    pub fraction: usize,
    pub fraction_start: usize,
    pub env: HashMap<String, String>,
    pub save_xfail_logs: bool,
    pub max_fails: Option<usize>,
    pub prefix: String,
    pub includes: Vec<RegexSet>,
    pub expectation: Expectation,
}

impl TestConfiguration {
    pub fn from_cli<S: AsRef<str>>(
        run: &CommandLineRunOptions,
        expectations_name: S,
    ) -> Result<TestConfiguration> {
        TestConfiguration::from_suite_config(run, &SubRunConfig::default(), expectations_name)
    }

    pub fn from_suite_config<S: AsRef<str>>(
        run: &CommandLineRunOptions,
        sub: &SubRunConfig,
        expectations_name: S,
    ) -> Result<TestConfiguration> {
        let top = &run.sub_config;

        let skips_files: Vec<_> = top.skips.iter().chain(&sub.skips).cloned().collect();
        let skips =
            parse_regex_set(read_lines(&skips_files)?).context("compiling skips regexes")?;

        let flakes_files: Vec<_> = top.flakes.iter().chain(&sub.flakes).cloned().collect();
        let flakes =
            parse_regex_set(read_lines(&flakes_files)?).context("compiling flakes regexes")?;

        let single_thread_files: Vec<_> = top
            .single_thread
            .iter()
            .chain(&sub.single_thread)
            .cloned()
            .collect();
        let single_thread = parse_regex_set(read_lines(&single_thread_files)?)
            .context("compiling single_thread regexes")?;

        let mut includes = Vec::new();
        if !sub.include.is_empty() {
            includes.push(parse_regex_set(&sub.include).context("compiling include filters")?);
        }
        if !top.include.is_empty() {
            includes.push(parse_regex_set(&top.include).context("compiling top include filters")?);
        }

        if top.baseline.is_some() && sub.baseline.is_some() {
            eprintln!("baseline may only be set on either the command line or per-suite.");
            std::process::exit(1);
        }
        let baseline = top.baseline.clone().or(sub.baseline.clone());

        // Apply global fraction to the suite's internal fraction.
        let fraction = sub.fraction.max(1) * top.fraction.max(1);
        let fraction_start = sub.fraction_start.max(1) + top.fraction_start.max(1) - 1;
        let timeout = sub.timeout.max(top.timeout);
        let env = sub.env.iter().chain(&top.env).cloned().collect();

        let expectations_name = sub
            .name
            .clone()
            .unwrap_or(expectations_name.as_ref().to_string());

        let expectation = Expectation {
            name: expectations_name,
            baseline,
            skips: skips_files,
            flakes: flakes_files,
        };

        Ok(TestConfiguration {
            output_dir: run.output_dir.to_path_buf(),
            shader_cache_dir: run.shader_cache_dir().clone(),
            skips,
            flakes,
            single_thread,
            baseline: read_baseline(expectation.baseline.as_ref())?,
            fraction,
            fraction_start,
            timeout: Duration::from_secs_f32(timeout),
            env,
            save_xfail_logs: run.save_xfail_logs,
            max_fails: run.max_fails,
            prefix: sub.prefix.clone().unwrap_or("".to_string()),
            includes,
            expectation,
        })
    }

    /// Returns an expectation (configuration output for Mesa CI auto-update
    /// systems) for just this one test configuration -- used for the non-suite
    /// command line runners.
    pub fn expectation(&self) -> Expectation {
        self.expectation.clone()
    }
}

#[derive(Default)]
pub struct TestGroups<'a> {
    // Tests to run multithreaded
    pub multi: Vec<(&'a dyn TestCommand, Vec<TestCase>)>,

    /// Tests to run single-threaded, after all the multithreaded tests run.
    pub single: Vec<(&'a dyn TestCommand, Vec<TestCase>)>,
}

impl<'a> TestGroups<'a> {
    pub fn new() -> Self {
        Default::default()
    }

    pub fn append(&mut self, other: TestGroups<'a>) {
        let mut other = other;
        self.multi.append(&mut other.multi);
        self.single.append(&mut other.single);
    }
}

#[derive(Clone)]
pub struct FailCounter<'a> {
    pub counter: Arc<AtomicUsize>,
    pub max_fails: Option<usize>,
    pub baseline: &'a RunnerResults,
    pub flakes: &'a regex::RegexSet,
}

impl FailCounter<'_> {
    pub fn max_reached(&self) -> bool {
        if let Some(max_fails) = self.max_fails {
            self.counter.load(Ordering::Relaxed) > max_fails
        } else {
            false
        }
    }

    pub fn add_test_result(&self, status: TestStatus, name: &str) {
        // Simply convert the TestStatus to RunnerStatus
        let mut zstatus = RunnerStatus::from_deqp(status);

        // If this test is expected to fail, revise its status
        if let Some(xfail) = self.baseline.get(name) {
            zstatus = zstatus.with_baseline(Some(xfail.status));
            debug!(
                "Found in baseline: {} {} -> {} ",
                xfail.test, xfail.status, zstatus
            );
        }

        //If this test is a known flake, revise its status
        if self.flakes.is_match(name) {
            zstatus = RunnerStatus::KnownFlake;
            debug!("Found in known_flakes: {} -> {} ", &name, zstatus);
        }

        if zstatus.include_in_max_fails() {
            debug!("Adding to max fail count: {} {}", name, zstatus);
            self.counter.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// This is implemented by each supported test suite.
pub trait TestCommand: Send + Sync {
    /// Must be implemented, returns the name of this TestCommand for logging errors.
    fn name(&self) -> &str;

    /// Must be implemented, returns the shared test configuration for this TestCommand.
    fn config(&self) -> &TestConfiguration;

    /// Optionally overridable method for logging on failure to point the user to
    /// more information about a specific failure (caselist, log file, etc).
    fn see_more(&self, caselist: &Caselist) -> String {
        format!("See {:?}", self.log_path(caselist).display())
    }

    fn skips(&self) -> &RegexSet {
        &self.config().skips
    }

    fn flakes(&self) -> &RegexSet {
        &self.config().flakes
    }

    fn baseline(&self) -> &RunnerResults {
        &self.config().baseline
    }

    fn baseline_status(&self, test: &str) -> Option<RunnerStatus> {
        self.baseline().get(test).map(|x| x.status)
    }

    fn translate_result(&self, result: &TestResult, caselist: &Caselist) -> RunnerStatus {
        let mut status = RunnerStatus::from_deqp(result.status)
            .with_baseline(self.baseline_status(&result.name));

        if !status.is_success() && self.flakes().is_match(&result.name) {
            status = RunnerStatus::KnownFlake;
        }

        if !status.is_success()
            || status == RunnerStatus::Flake
            || status == RunnerStatus::KnownFlake
        {
            error!(
                "Test {}: {}: {}",
                &result.name,
                status,
                self.see_more(caselist)
            );
        }

        status
    }

    fn skip_test(&self, test: &str) -> bool {
        self.skips().is_match(test)
    }

    fn prepare(&self, caselist: &Caselist) -> Result<Command>;

    /// Invokes the test suite's result parser on stdout.
    fn parse_results(
        &self,
        caselist: &Caselist,
        stdout: TimeoutChildStdout,
        timer: Option<Timer>,
        fail_counter: Option<FailCounter>,
    ) -> Result<CaselistResult>;

    /// Used for doing any extra logging that might need to be done for failed tests.
    fn handle_result(
        &self,
        _caselist: &Caselist,
        _result: &TestResult,
        _status: &RunnerStatus,
    ) -> Result<()> {
        Ok(())
    }

    fn log_path(&self, caselist: &Caselist) -> PathBuf {
        self.caselist_file_path(caselist, "log")
    }

    /// Overrideable hook for whether a log should be always be saved. Sometimes
    /// there's a test that collects general implementation details (API
    /// version, extensions) that might be useful for the user to always have,
    /// for sanity-checking that the run tested what they intended.
    fn should_save_log(&self, _caselist: &Caselist) -> bool {
        false
    }

    /// Hook for cleaning up anything necessary after running a test binary
    /// (like removing logs that shouldn't be saved for all the passing tests).
    fn clean(&self, _caselist: &Caselist, _results: &[RunnerResult]) -> Result<()> {
        Ok(())
    }

    /// By default, sets the last test result with Crash if the binary crashed
    /// after emitting test results.  Can also be overridden if the exit status
    /// is what determines test success/failure.
    fn handle_exit_status(&self, code: Option<i32>, some_result: Option<&mut TestResult>) {
        // If the process crashed, then report the case crashed
        // regardless of whether it produced a plausible result string.
        match code {
            Some(0) | Some(1) => {}
            _ => {
                if let Some(result) = some_result {
                    if result.status != TestStatus::Timeout {
                        result.status = TestStatus::Crash;
                    }
                }
            }
        }
    }

    /// Invokes the test command on a list of testcases. This is common code
    /// because of the trickiness in handling timeouts, whether logs should be
    /// saved, etc.
    fn run(
        &self,
        caselist: &Caselist,
        fail_counter: Option<FailCounter>,
    ) -> Result<Vec<RunnerResult>> {
        debug!("Begin caselist {}", caselist);

        let mut command = self.prepare(caselist)?;
        let command_line = format!("{:?}", command);

        let start = Instant::now();

        let timer = Timer::new(self.config().timeout);
        let mut child = command
            .spawn()
            .with_context(|| format!("Failed to spawn {}", &command_line))?
            .with_timeout(timer.clone());
        let stdout = child.stdout().context("opening stdout")?;

        let results = self
            .parse_results(caselist, stdout, Some(timer), fail_counter)
            .context("parsing results");

        // The child should have run to completion based on the parser consuming its output,
        // but if we had a timeout or parse failure then we want to kill this run.
        let _ = child.kill();

        // Make sure we reap the child process.
        let status = child.wait().context("waiting for child")?;

        let CaselistResult {
            mut results,
            stdout,
        } = results.context("parsing results")?;

        self.handle_exit_status(status.code(), results.last_mut());

        let stderr: Vec<String> = BufReader::new(child.stderr().context("opening stderr")?)
            .lines()
            .map_while(Result::ok)
            .collect();

        for line in &stderr {
            // If the driver has ASan enabled and it detected leaks, then mark
            // all the tests in the caselist as failed (since we don't know who
            // to assign the failure to).
            if line.contains("ERROR: LeakSanitizer: detected memory leaks") {
                error!(
                    "{}: Leak detected, marking caselist as failed ({})",
                    self.name(),
                    self.see_more(caselist)
                );
                for result in results.iter_mut() {
                    result.status = TestStatus::Fail;
                }
            }
            if self.log_stderr() {
                error!("{} error: {}", self.name(), line);
            }
        }

        let mut runner_results: Vec<RunnerResult> = Vec::new();
        let mut save_log = self.should_save_log(caselist) || results.is_empty();
        for result in &mut results {
            result.name = format!("{}{}", self.prefix(), &result.name);
            for subtest in &mut result.subtests {
                subtest.name = format!("{}@{}", &result.name, &subtest.name);

                if self.skip_test(&subtest.name) {
                    error!(
                        "Skip list matches subtest {}, but you can't skip execution of subtests.",
                        &subtest.name
                    );
                }

                runner_results.push(RunnerResult {
                    test: subtest.name.to_owned(),
                    status: self.translate_result(subtest, caselist),
                    raw_status: RunnerStatus::from_deqp(subtest.status),
                    duration: subtest.duration.as_secs_f32(),
                    subtest: true,
                });
            }

            let status = self.translate_result(result, caselist);
            if status.should_save_logs(self.config().save_xfail_logs) {
                save_log = true;
            }

            self.handle_result(caselist, result, &status)?;

            runner_results.push(RunnerResult {
                test: result.name.to_owned(),
                status,
                raw_status: RunnerStatus::from_deqp(result.status),
                duration: result.duration.as_secs_f32(),
                subtest: false,
            });
        }

        if save_log {
            let mut file = File::create(self.log_path(caselist)).context("opening log file")?;

            fn write_output(file: &mut File, name: &str, out: &[String]) -> Result<()> {
                if out.is_empty() {
                    writeln!(file, "{}: (empty)", name)?;
                } else {
                    writeln!(file, "{}:", name)?;
                    writeln!(file, "-------")?;
                    for line in out {
                        writeln!(file, "{}", line)?;
                    }
                }
                Ok(())
            }

            // Use a closure to wrap all the try operator paths with one .context().
            || -> Result<()> {
                writeln!(file, "command: {}", command_line)?;
                writeln!(file, "pid: {}", child.id())?;
                writeln!(file, "exit status: {}", status)?;
                writeln!(file, "runtime: {:.1}s", start.elapsed().as_secs_f32())?;
                write_output(&mut file, "stdout", &stdout)?;
                write_output(&mut file, "stderr", &stderr)?;
                Ok(())
            }()
            .context("writing log file")?;
        }

        self.clean(caselist, &runner_results)?;

        debug!("End caselist {}", caselist);

        Ok(runner_results)
    }

    /// Loop invoking the list of cases, where we run again to check if it was
    /// just a flake if an unexpected result occurs.
    fn run_caselist_and_flake_detect(
        &self,
        caselist: &mut Caselist,
        fail_counter: FailCounter,
    ) -> Result<Vec<RunnerResult>> {
        // Sort the caselists within test groups.  dEQP runs tests in sorted order, and when one
        // is debugging a failure in one case in a caselist, it can be nice to be able to easily trim
        // all of the caselist appearing after the failure, to reduce runtime.
        caselist.tests.sort_by(|x, y| x.name().cmp(y.name()));

        caselist.run_id += 1;
        let mut results = self.run(caselist, Some(fail_counter.clone()))?;
        // If we made no more progress on the whole caselist,
        // then dEQP doesn't know about some of our tests and they'll report Missing.
        if results.is_empty() {
            anyhow::bail!(
                "No results parsed.  Is your caselist out of sync with your deqp binary?"
            );
        }

        if fail_counter.max_reached() {
            return Ok(results);
        }

        // If any results came back with an unexpected failure, run the caselist again
        // to see if we get the same results, and mark any changing results as flaky tests.
        if results.iter().any(|x| !x.status.is_success()) {
            caselist.run_id += 1;
            let retest_results = self.run(caselist, None)?;
            for pair in results.iter_mut().zip(retest_results.iter()) {
                if pair.0.status != pair.1.status {
                    pair.0.status = RunnerStatus::Flake;
                }
            }
        }

        Ok(results)
    }

    fn process_caselist(
        &self,
        tests: Vec<TestCase>,
        caselist_id: u32,
        fail_counter: FailCounter,
    ) -> Result<Vec<RunnerResult>> {
        let mut caselist_results: Vec<RunnerResult> = Vec::new();
        let mut remaining_tests = Vec::new();
        for test in tests {
            // Get the test name with the group prefix.
            let name = if !self.prefix().is_empty() {
                self.prefix().to_owned() + test.name()
            } else {
                test.name().to_owned()
            };

            if self.skip_test(&name) {
                caselist_results.push(RunnerResult {
                    test: name,
                    status: RunnerStatus::Skip,
                    raw_status: RunnerStatus::Skip,
                    duration: Default::default(),
                    subtest: false,
                });
            } else {
                remaining_tests.push(test);
            }
        }

        let mut caselist = Caselist {
            caselist_id,
            run_id: 0,
            tests: remaining_tests,
        };

        while !caselist.tests.is_empty() {
            let results = self.run_caselist_and_flake_detect(&mut caselist, fail_counter.clone());

            match results {
                Ok(results) => {
                    for result in results {
                        /* Remove the reported test from our list of tests to run.  If it's not in our list, then it's
                         * a subtest.
                         */
                        if let Some(position) = caselist
                            .tests
                            .iter()
                            .position(|x| x.name() == result.test.trim_start_matches(self.prefix()))
                        {
                            caselist.tests.swap_remove(position);
                        } else if !result.subtest {
                            error!(
                                "Top-level test result for {} not found in list of tests to run.",
                                &result.test
                            );
                        }

                        caselist_results.push(result);
                    }

                    if fail_counter.max_reached() {
                        break;
                    }
                }
                Err(e) => {
                    error!(
                        "Failure getting run results: {:#} ({})",
                        e,
                        self.see_more(&caselist)
                    );

                    for test in caselist.tests {
                        caselist_results.push(RunnerResult {
                            test: self.prefix().to_owned() + test.name(),
                            status: RunnerStatus::Missing,
                            raw_status: RunnerStatus::Missing,
                            duration: Default::default(),
                            subtest: false,
                        });
                    }
                    break;
                }
            }
        }

        Ok(caselist_results)
    }

    fn split_tests_to_groups<'d>(
        &'d self,
        mut tests: Vec<TestCase>,
        group_config: &TestGroupConfig,
    ) -> Result<TestGroups<'d>>
    where
        Self: Sized,
    {
        let tests_per_group = group_config
            .tests_per_group
            .unwrap_or(TestGroupConfig::DEFAULT_TESTS_PER_GROUP);
        if tests_per_group < 1 {
            bail!("tests_per_group must be >= 1.");
        }

        // Shuffle the test groups using a deterministic RNG so that every run gets the same shuffle.
        tests.shuffle(&mut StdRng::from_seed([0x3bu8; 32]));

        // Apply fraction after shuffling so the fraction is more uniform across
        // test namespace (and hopefully test space as well).
        let mut tests = tests
            .into_iter()
            .skip(self.config().fraction_start - 1)
            .step_by(self.config().fraction)
            .map(|test| {
                let name = self.prefix().to_owned() + test.name();
                (test, name)
            })
            .filter(|(_, name)| self.config().includes.iter().all(|x| x.is_match(name)))
            .collect::<Vec<_>>();

        if !group_config.no_contiguous_caselists {
            // dEQP-VK has very high overhead enumerating tests, and in
            // setup/teardown of the test groups as it iterates through them,
            // and the shuffled caselists mean that each deqp invocation ends up
            // having to hit most of the test groups.  If we hand it a caselist
            // with a subset of the test groups in it, that avoids a whole bunch
            // of the enumeration overhead, saving up to 10-20% of runtime.
            //
            // The downside to doing so is that it tortures drivers less -- part
            // of the benefit of each caselist having scattershot coverage of
            // the dEQP test name space is that it pressures drivers on their
            // entering and exiting of various modes they might have.
            tests.sort_by(|x, y| x.1.cmp(&y.1));
        }

        let rayon_threads = rayon::current_num_threads();
        let tests_per_group = usize::max(
            1,
            usize::min(
                (tests.len() + rayon_threads - 1) / rayon_threads,
                tests_per_group,
            ),
        );

        let mut test_groups = TestGroups::new();
        let mut next_multi = Vec::new();
        let mut next_single = Vec::new();
        for (test, name) in tests.into_iter() {
            if test.single_threaded() || self.config().single_thread.is_match(&name) {
                next_single.push(test);
                if next_single.len() == tests_per_group {
                    test_groups
                        .single
                        .push((self, core::mem::take(&mut next_single)))
                }
            } else {
                next_multi.push(test);
                if next_multi.len() == tests_per_group {
                    test_groups
                        .multi
                        .push((self, core::mem::take(&mut next_multi)))
                }
            }
        }
        if !next_multi.is_empty() {
            test_groups.multi.push((self, next_multi));
        }
        if !next_single.is_empty() {
            test_groups.single.push((self, next_single));
        }

        if !test_groups.multi.is_empty() {
            println!(
                "Running {} on {} threads in {}-test groups",
                self.name(),
                rayon_threads,
                test_groups
                    .multi
                    .first()
                    .map(|(_, tests)| tests.len())
                    .unwrap_or(0),
            );
        }

        if !test_groups.single.is_empty() {
            println!(
                "Running {} single-threaded {} tests",
                test_groups.single.iter().map(|x| x.1.len()).sum::<usize>(),
                self.name(),
            );
        }

        Ok(test_groups)
    }

    fn caselist_file_path(&self, caselist: &Caselist, suffix: &str) -> PathBuf {
        self.config().output_dir.join(caselist.file_name(suffix))
    }

    fn absolute_caselist_file_path(&self, caselist: &Caselist, suffix: &str) -> Result<PathBuf> {
        Ok(self
            .config()
            .output_dir
            .canonicalize()?
            .join(caselist.file_name(suffix)))
    }

    /// Optional prefix to add to the test names, to distinguish between
    /// testsuite variations (like enabled debug knobs) in a `deqp-runner suite`
    /// invocation.
    fn prefix(&self) -> &str {
        &self.config().prefix
    }

    /// For most test suites, we want to log stderr output to the console to
    /// highlight issues.  Some may want to override that, though.
    fn log_stderr(&self) -> bool {
        true
    }
}

/// Some [TestCommand] implementations need more than a string test name to
/// invoke their test binary.  All of those variants are in this enum so that
/// the core [parallel_test] can talk about lists of TestCases, while the
/// specific [TestCommand] implementation can match the subtype out to get at
/// the test's details.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum TestCase {
    Named(String),
    Binary(Box<BinaryTest>),
}

/// TestCase struct for test commands where each test is a separate binary and set of args.
#[derive(Debug, Eq, PartialEq, Clone, Hash)]
pub struct BinaryTest {
    pub name: String,
    pub binary: String,
    pub args: Vec<String>,
    pub single_threaded: bool,
}

impl TestCase {
    pub fn name(&self) -> &str {
        match self {
            TestCase::Named(name) => name,
            TestCase::Binary(test) => &test.name,
        }
    }

    pub fn single_threaded(&self) -> bool {
        match self {
            TestCase::Named(_) => false,
            TestCase::Binary(test) => test.single_threaded,
        }
    }
}

impl From<BinaryTest> for TestCase {
    fn from(value: BinaryTest) -> Self {
        TestCase::Binary(Box::new(value))
    }
}

#[derive(Eq, Clone, Hash, PartialEq)]
pub struct Caselist {
    pub caselist_id: u32,
    pub run_id: u32,
    pub tests: Vec<TestCase>,
}

impl Caselist {
    pub fn file_name(&self, suffix: &str) -> String {
        // Name the caselist (and run log) according to the test name if it's a
        // single test, but limit it to prevent path length errors on dEQP test
        // names.
        if self.tests.len() == 1 && self.tests[0].name().len() < 100 {
            let test = self.tests[0].name().replace("/", "_");
            format!("{test}.c{}.r{}.{suffix}", self.caselist_id, self.run_id)
        } else {
            format!("c{}.r{}.{}", self.caselist_id, self.run_id, suffix)
        }
    }
}

impl std::fmt::Display for Caselist {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.tests.len() == 1 {
            write!(
                f,
                "{}.c{}.r{}",
                self.tests[0].name(),
                self.caselist_id,
                self.run_id
            )
        } else {
            write!(f, "c{}.r{}", self.caselist_id, self.run_id)
        }
    }
}

/// trait for TestCommands that run a single test per test group.
pub trait SingleTestCommand: TestCommand {
    fn test_groups<'d>(&'d self, tests: Vec<TestCase>) -> Result<TestGroups<'d>>
    where
        Self: Sized,
    {
        let groups = self.split_tests_to_groups(tests, &TestGroupConfig::single_test())?;

        Ok(groups)
    }
}

/// trait for TestCommands that run a single BinaryTest per test group.
pub trait SingleBinaryTestCommand: SingleTestCommand {
    /// Sanity-checks and returns the BinaryTest that the test list contains.
    fn current_test<'a>(&self, caselist: &'a Caselist) -> &'a BinaryTest {
        assert_eq!(caselist.tests.len(), 1);
        let test = &caselist.tests[0];

        match test {
            TestCase::Binary(t) => t,
            _ => panic!("Invalid case"),
        }
    }
}

/// trait for TestCommands that run a single TestCase::Named() per test group.
pub trait SingleNamedTestCommand: SingleTestCommand {
    /// Sanity-checks and returns the test name in the test list.
    fn current_test<'a>(&self, caselist: &'a Caselist) -> &'a String {
        assert_eq!(caselist.tests.len(), 1);
        let test = &caselist.tests[0];

        match test {
            TestCase::Named(t) => t,
            _ => panic!("Invalid case"),
        }
    }
}

impl AsRef<str> for TestCase {
    fn as_ref(&self) -> &str {
        self.name()
    }
}

impl AsRef<TestCase> for TestCase {
    fn as_ref(&self) -> &TestCase {
        self
    }
}

fn results_collection<W: Write>(
    status_output: &mut W,
    run_results: &mut RunnerResults,
    total_tests: u32,
    receiver: Receiver<Result<Vec<RunnerResult>>>,
) {
    let update_interval = Duration::new(2, 0);

    run_results.status_update(status_output, total_tests);
    let mut last_status_update = Instant::now();

    loop {
        let now = Instant::now();
        let next_status_update = last_status_update
            .checked_add(update_interval)
            .unwrap_or(now);
        let timeout = next_status_update
            .checked_duration_since(now)
            .unwrap_or_else(|| {
                run_results.status_update(status_output, total_tests);
                last_status_update = now;
                update_interval
            });

        match receiver.recv_timeout(timeout) {
            Ok(group_results) => match group_results {
                Ok(group_results) => {
                    for result in group_results {
                        run_results.record_result(result);
                    }
                }
                Err(e) => {
                    println!("Error: {}", e);
                }
            },
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }

    // Always print the final results
    run_results.status_update(status_output, total_tests);
}

/// The heart of deqp-runner: this distributes the list of test groups (each a
/// [TestCommand] and list of tests to run an invocation of that command) to the
/// thread pool to parallelize running them across cores, collecting the results
/// to the [RunnerResults] and logging incremental status to the console along
/// the way.
pub fn parallel_test(
    status_output: impl Write + Sync + Send,
    test_groups: TestGroups,
) -> Result<RunnerResults> {
    let test_count = test_groups
        .multi
        .iter()
        .chain(&test_groups.single)
        .map(|x| x.1.len() as u32)
        .sum();

    let (test_command, _) = test_groups.multi.first().unwrap();
    let fail_counter = FailCounter {
        counter: Arc::new(AtomicUsize::new(0)),
        baseline: &test_command.config().baseline,
        flakes: &test_command.config().flakes,
        max_fails: test_command.config().max_fails,
    };

    let mut run_results = RunnerResults::new();

    // Make a channel for the parallel iterator to send results to, which is what will be
    // printing the console status output but also computing the run_results.
    let (sender, receiver) = channel::<Result<Vec<RunnerResult>>>();

    let mut status_output = status_output;

    crossbeam_utils::thread::scope(|s| {
        // Spawn the results collection in a crossbeam scope, so that it doesn't
        // take a slot in rayon's thread pool.
        s.spawn(|_| results_collection(&mut status_output, &mut run_results, test_count, receiver));

        // Rayon parallel iterator takes our vector and runs it on its thread
        // pool.
        let multi_groups = test_groups.multi.len();
        let test_iter = test_groups.multi.into_iter().enumerate().par_bridge();

        test_iter
            .try_for_each_with(sender.clone(), |sender, item| {
                if fail_counter.max_reached() {
                    return Ok(());
                }
                let (i, (command, tests)) = item;
                let ret = command.process_caselist(tests, i as u32, fail_counter.clone());
                sender.send(ret)
            })
            .unwrap();

        if !test_groups.single.is_empty() {
            info!("Starting single-threaded testing.")
        }
        for (idx, (command, tests)) in test_groups.single.into_iter().enumerate() {
            let caselist = multi_groups + idx;
            let ret = command.process_caselist(tests, caselist as u32, fail_counter.clone());
            sender.send(ret).unwrap();
        }

        // Hang up the sender so that results collection can terminate.
        drop(sender);

        // As we leave this scope, crossbeam will join the results collection
        // thread.  Note that it terminates cleanly because we moved the sender
        // into the rayon iterator.
    })
    .unwrap();

    if fail_counter.max_reached() {
        run_results.max_fails_reached = true;
    }

    Ok(run_results)
}

/// Returns the thread index, used in various [TestCommand] implementations to
/// have separate paths per thread to avoid races between tests being run in
/// parallel.
///
/// Note that single-threaded testing is outside of rayon, so we need to give a
/// default for that case.
pub fn runner_thread_index() -> Result<usize> {
    Ok(rayon::current_thread_index().unwrap_or(1))
}

/// Parses a deqp-runner regex set list, used for the skips/flakes/single-thread
/// lists that the user specifies.  We ignore empty lines and lines starting
/// with "#", so you can keep notes about why tests are disabled or flaky.
pub fn parse_regex_set<I, S>(exprs: I) -> Result<RegexSet>
where
    S: AsRef<str>,
    I: IntoIterator<Item = S>,
{
    let lines: Vec<_> = exprs
        .into_iter()
        .filter(|x| !x.as_ref().is_empty() && !x.as_ref().starts_with('#'))
        .map(|x| escape_dots_if_no_regex(x.as_ref()))
        .collect();

    for line in &lines {
        if let Some(after_comma) = line.rsplit(',').next() {
            if after_comma.parse::<RunnerStatus>().is_ok() {
                bail!(
                    "regex line appears to incorrectly contain a result status: {}",
                    line
                );
            }
        }
    }
    RegexSet::new(lines).context("Parsing regex set")
}

/// Common helper for reading the lines of a caselist/baseline/skips/flakes
/// file, producing useful error context.
pub fn read_lines<I: IntoIterator<Item = impl AsRef<Path>>>(files: I) -> Result<Vec<String>> {
    let mut lines: Vec<String> = Vec::new();

    for path in files {
        let mut path: &Path = path.as_ref();
        let mut path_compressed: PathBuf = path.to_path_buf();

        // always try append zst extension (and keep existing one, e.g. .txt)
        let ext = if let Some(file_ext) = path.extension().and_then(|ext| ext.to_str()) {
            format!("{}.zst", file_ext)
        } else {
            (".zst").to_string()
        };

        path_compressed.set_extension(ext);
        if path_compressed.exists() {
            path = path_compressed.as_ref();
        }
        let file = File::open(path).with_context(|| format!("opening path: {}", path.display()))?;
        let reader: Box<dyn Read> = match path.extension().and_then(OsStr::to_str) {
            Some("zst") => Box::new(Decoder::new(file).unwrap()),
            _ => Box::new(file),
        };

        for line in BufReader::new(reader).lines() {
            let line = line.with_context(|| format!("reading line from {}", path.display()))?;
            // In newer dEQP, vk-master.txt just contains a list of .txt
            // caselist files relative to its current path, so recursively read
            // thoseand append their contents.
            if line.ends_with(".txt") || line.ends_with(".txt.zst") {
                let sub_path = path.parent().context("Getting path parent dir")?.join(line);

                lines.extend_from_slice(
                    &read_lines([sub_path.as_path()])
                        .with_context(|| format!("reading sub-caselist {}", sub_path.display()))?,
                );
            } else {
                lines.push(line)
            }
        }
    }
    Ok(lines)
}

/// Called with the results of a [parallel_test], this outputs the `results.csv`
/// (all results with timings) and the `failures.csv` (unexpected results for
/// the user the user needs to debug, or to use as their `--baseline` for future
/// regression testing).  Also prints a summary of failures, flakes, and
/// runtimes for management of test runs.
pub fn process_results(
    results: &RunnerResults,
    output_dir: &Path,
    summary_limit: usize,
    expectations: &[Expectation],
) -> Result<()> {
    results.write_results(&mut File::create(output_dir.join("results.csv"))?)?;
    results.write_failures(&mut File::create(output_dir.join("failures.csv"))?, false)?;
    results.write_failures(
        &mut File::create(output_dir.join("failures-all.csv"))?,
        true,
    )?;

    results.print_summary(if summary_limit == 0 {
        usize::MAX
    } else {
        summary_limit
    });

    serde_json::to_writer_pretty(
        &mut File::create(output_dir.join("expectations.json"))?,
        expectations,
    )?;

    if !results.is_success() {
        if !results.is_regression() {
            std::process::exit(2);
        }

        std::process::exit(1);
    }

    Ok(())
}

/// Reads in the `--baseline` argument of expected-failing tests.  Baselines are
/// of the same format as a `failures.csv` so you can use your first run as the
/// baseline for future runs.
pub fn read_baseline(path: Option<&PathBuf>) -> Result<RunnerResults> {
    match path {
        Some(path) => {
            let mut file = File::open(path).context("Reading baseline")?;
            RunnerResults::from_csv(&mut file)
        }
        None => Ok(RunnerResults::new()),
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Expectation {
    pub name: String,
    pub baseline: Option<PathBuf>,
    pub flakes: Vec<PathBuf>,
    pub skips: Vec<PathBuf>,
}

impl Expectation {
    pub fn from_sub_run_config(config: &SubRunConfig, name: &str) -> Expectation {
        Expectation {
            name: name.to_string(),
            baseline: config.baseline.clone(),
            flakes: config.flakes.clone(),
            skips: config.skips.clone(),
        }
    }
}

#[derive(Deserialize)]
pub struct Expectations {
    pub expectations: Vec<Expectation>,
}

impl Expectations {
    pub fn new() -> Expectations {
        Expectations {
            expectations: Vec::new(),
        }
    }

    // Mainly used for unit/integration testing
    pub fn from_json(file: &File) -> Result<Expectations> {
        Ok(Expectations {
            expectations: serde_json::from_reader(file).context("parsing expectations")?,
        })
    }
}

impl Default for Expectations {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::io::BufRead;
    use std::process::{Command, Stdio};

    struct MockParallelSingleTestCommand {
        config: TestConfiguration,
        multi_running: AtomicUsize,
        single_running: AtomicUsize,
    }
    impl TestCommand for MockParallelSingleTestCommand {
        fn name(&self) -> &str {
            "mock_parallel_single"
        }

        fn config(&self) -> &TestConfiguration {
            &self.config
        }

        fn prepare(&self, caselist: &Caselist) -> Result<Command> {
            let test = self.current_test(caselist);
            println!("starting {}", test.name);

            if test.single_threaded {
                let single_running = self.single_running.fetch_add(1, Ordering::SeqCst);
                assert_eq!(single_running, 0);
            } else {
                self.multi_running.fetch_add(1, Ordering::SeqCst);
                assert_eq!(self.single_running.load(Ordering::SeqCst), 0)
            }

            let mut command = Command::new(&test.binary);
            command.stdout(Stdio::piped());
            command.stderr(Stdio::piped());
            command.args(&test.args);
            Ok(command)
        }

        fn clean(&self, caselist: &Caselist, _results: &[RunnerResult]) -> Result<()> {
            let test = self.current_test(caselist);
            println!("cleaning {}", test.name);

            if test.single_threaded {
                let single_running = self.single_running.fetch_sub(1, Ordering::SeqCst);
                assert_eq!(single_running, 1);
                assert_eq!(self.multi_running.load(Ordering::SeqCst), 0)
            } else {
                self.multi_running.fetch_sub(1, Ordering::SeqCst);
                assert_eq!(self.single_running.load(Ordering::SeqCst), 0)
            }

            Ok(())
        }

        fn parse_results(
            &self,
            caselist: &Caselist,
            stdout: TimeoutChildStdout,
            _timer: Option<Timer>,
            _fail_counter: Option<FailCounter>,
        ) -> Result<CaselistResult> {
            let test = self.current_test(caselist);

            let stdout = BufReader::new(stdout);
            for _ in stdout.lines() {}

            Ok(CaselistResult {
                results: vec![TestResult {
                    name: test.name.clone(),
                    status: TestStatus::Pass,
                    duration: Duration::from_secs_f32(0.0),
                    subtests: vec![],
                }],

                stdout: vec![],
            })
        }
    }

    impl SingleTestCommand for MockParallelSingleTestCommand {}
    impl SingleBinaryTestCommand for MockParallelSingleTestCommand {}

    #[cfg(unix)]
    #[test]
    fn parallel_single_test() {
        // Uncomment for useful logging (we don't do it normally to avoid
        // let _ = stderrlog::new().init();

        let output_dir = tempfile::tempdir().context("Creating tempdir").unwrap();

        // Uncomment to go digging in the output.
        // let output_dir = output_dir.into_path();

        let run = CommandLineRunOptions {
            output_dir: PathBuf::from(output_dir.as_ref()),
            shader_cache_dir: None,
            sub_config: SubRunConfig {
                timeout: 2.0,
                ..Default::default()
            },
            jobs: 0,
            summary_limit: 0,
            verbose: 2,
            timestamp: None,
            save_xfail_logs: true,
            max_fails: None,
        };

        let config = TestConfiguration::from_cli(&run, "parsingle").unwrap();
        let cmd = MockParallelSingleTestCommand {
            config,
            multi_running: AtomicUsize::new(0),
            single_running: AtomicUsize::new(0),
        };

        let mut tests = Vec::new();
        for i in 0..20 {
            tests.push(
                BinaryTest {
                    name: format!("multi{i}"),
                    binary: "sleep".to_string(),
                    args: vec![".1".to_string()],
                    single_threaded: false,
                }
                .into(),
            );
        }
        for i in 0..5 {
            tests.push(
                BinaryTest {
                    name: format!("single{i}"),
                    binary: "sleep".to_string(),
                    args: vec![".1".to_string()],
                    single_threaded: true,
                }
                .into(),
            );
        }
        let test_groups = cmd
            .split_tests_to_groups(tests, &TestGroupConfig::single_test())
            .unwrap();

        let results = parallel_test(std::io::stdout(), test_groups);
        let results = results.unwrap();

        // No asserting on the result pass counts, since we may have timeouts.
        assert_eq!(results.result_counts.total, 25);
    }

    fn split_named_tests(group_config: &TestGroupConfig) -> Vec<Vec<String>> {
        let output_dir = tempfile::tempdir().context("Creating tempdir").unwrap();
        let run = CommandLineRunOptions {
            output_dir: PathBuf::from(output_dir.as_ref()),
            shader_cache_dir: None,
            sub_config: Default::default(),
            jobs: 0,
            summary_limit: 0,
            verbose: 0,
            timestamp: None,
            save_xfail_logs: false,
            max_fails: None,
        };
        let cmd = MockParallelSingleTestCommand {
            config: TestConfiguration::from_cli(&run, "split").unwrap(),
            multi_running: AtomicUsize::new(0),
            single_running: AtomicUsize::new(0),
        };

        let tests = (0..1000)
            .map(|i| TestCase::Named(format!("test.{i:04}")))
            .collect();
        let groups = cmd.split_tests_to_groups(tests, group_config).unwrap();
        assert!(groups.single.is_empty());
        groups
            .multi
            .into_iter()
            .map(|(_, tests)| tests.iter().map(|t| t.name().to_string()).collect())
            .collect()
    }

    #[test]
    fn split_tests_contiguous_caselists() {
        let groups = split_named_tests(&TestGroupConfig {
            tests_per_group: Some(10),
            no_contiguous_caselists: false,
        });

        // Concatenating the groups gives the whole sorted test list, so each
        // group is a contiguous range of it.
        let all: Vec<String> = groups.concat();
        let mut sorted = all.clone();
        sorted.sort();
        assert_eq!(all, sorted);
        assert_eq!(all.len(), 1000);
    }

    #[test]
    fn split_tests_no_contiguous_caselists() {
        let groups = split_named_tests(&TestGroupConfig {
            tests_per_group: Some(10),
            no_contiguous_caselists: true,
        });

        let all: Vec<String> = groups.concat();
        let mut sorted = all.clone();
        sorted.sort();
        assert_ne!(all, sorted);
        assert_eq!(all.len(), 1000);
    }
}
