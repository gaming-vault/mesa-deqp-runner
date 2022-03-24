use anyhow::Result;
use log::*;
use std::io::{BufRead, BufReader, ErrorKind, Read};
use std::mem;
use std::os::unix::io::AsRawFd;
use std::time::{Duration, Instant};
use timeout_readwrite::TimeoutReader;

// See s_qpTestResultMap in qpTestLog.c
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TestStatus {
    Pass,
    Fail,
    QualityWarning,
    CompatibilityWarning,
    Pending,
    NotSupported,
    ResourceError,
    InternalError,
    Crash,
    Timeout,
    Waiver,
}

#[derive(Debug)]
pub struct TestResult {
    pub name: String,
    pub status: TestStatus,
    pub duration: Duration,
    pub subtests: Vec<TestResult>,
}

#[derive(Debug)]
pub struct CaselistResult {
    pub results: Vec<TestResult>,
    pub stdout: Vec<String>,
}

// For comparing equality, we ignore the test runtime (particularly of use for the unit tests )
impl PartialEq for TestResult {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && self.status == other.status && self.subtests == other.subtests
    }
}

// For comparing equality, we ignore the test runtime (particularly of use for the unit tests )
impl PartialEq for CaselistResult {
    fn eq(&self, other: &Self) -> bool {
        self.results == other.results && self.stdout == other.stdout
    }
}

#[derive(Debug)]
pub enum ParserState {
    BeginTest(String),
    SubTest(String, TestStatus),
    EndTest(TestStatus),
}

pub trait ResultParser {
    fn initialize(&mut self) -> Option<ParserState> {
        None
    }

    fn parse_line(&mut self, line: &str) -> Result<Option<ParserState>>;

    fn parse(mut self, output: impl Read) -> Result<CaselistResult>
    where
        Self: Sized,
    {
        let output = BufReader::new(output);
        let mut stdout: Vec<String> = Vec::new();

        let mut reason = None;
        let mut current_test = None;
        let mut results = Vec::new();
        let mut subtests = Vec::new();
        let mut subtest_start = None;

        fn push_result(
            results: &mut Vec<TestResult>,
            name: String,
            status: TestStatus,
            time: Instant,
            subtests: Vec<TestResult>,
        ) {
            // Check for duplicate test result
            if let Some(pos) = results.iter().position(|x: &TestResult| x.name == name) {
                error!("Duplicate test found, marking test failed: {}", name);
                results[pos].status = TestStatus::Fail;
            } else {
                results.push(TestResult {
                    name,
                    status,
                    duration: time.elapsed(),
                    subtests,
                });
            }
        }

        if let Some(state) = self.initialize() {
            match state {
                ParserState::BeginTest(name) => {
                    current_test = Some((name, Instant::now()));
                    subtest_start = Some(Instant::now());
                }
                _ => panic!("Unexpected state while initializing parser: {:?}", state),
            }
        }

        for line in output.lines() {
            let line = match line {
                Ok(line) => line,
                Err(e) => {
                    if let ErrorKind::TimedOut = e.kind() {
                        reason = Some(TestStatus::Timeout);
                    } else {
                        reason = Some(TestStatus::Crash);
                    }
                    break;
                }
            };

            stdout.push(line);
            let line = stdout.last().unwrap();

            if let Some(state) = self.parse_line(line)? {
                match state {
                    ParserState::BeginTest(name) => {
                        current_test = Some((name, Instant::now()));
                        subtest_start = Some(Instant::now());
                    }
                    ParserState::SubTest(name, status) => {
                        let time = subtest_start.replace(Instant::now()).unwrap();
                        push_result(&mut subtests, name, status, time, vec![]);
                    }
                    ParserState::EndTest(status) => {
                        if let Some((name, time)) = current_test.take() {
                            push_result(&mut results, name, status, time, mem::take(&mut subtests));
                        }
                        subtest_start = None;
                    }
                }
            }
        }

        // End current test if any
        if let Some((name, time)) = current_test.take() {
            let status = reason.unwrap_or(TestStatus::Crash);
            push_result(&mut results, name, status, time, mem::take(&mut subtests));
        }

        Ok(CaselistResult { results, stdout })
    }

    fn parse_with_timeout(
        self,
        output: impl Read + AsRawFd,
        timeout: Duration,
    ) -> Result<CaselistResult>
    where
        Self: Sized,
    {
        self.parse(TimeoutReader::new(output, timeout))
    }
}
